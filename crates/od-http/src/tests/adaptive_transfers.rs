use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_waiting_for_a_shared_slot_do_not_train_the_host_profile() {
    let server = TestServer::start(ServerConfig {
        size: 6 * MIB,
        per_connection_bps: Some(MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let budget = Arc::new(crate::budget::ConnectionBudget::new(1, 1));
    let downloader = crate::Downloader::new(client().unwrap(), budget.clone());
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("limited.bin");
    let progress = Arc::new(Progress::default());
    tokio::time::timeout(
        Duration::from_secs(25),
        downloader.download(
            &server.url,
            &destination,
            &DownloadOptions {
                adaptive: true,
                connections: 2,
                min_split: MIB / 2,
                ..Default::default()
            },
            progress.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(progress.target_connections.load(Ordering::Relaxed), 2);
    assert_eq!(progress.connection_feedback().best_connections, None);
    assert_eq!(progress.active_connections.load(Ordering::Relaxed), 0);
    assert_content(&destination, 6 * MIB);
}

#[tokio::test]
async fn a_download_uses_a_restored_best_count_but_rechecks_range_support() {
    let server = TestServer::start(ServerConfig {
        size: 2 * MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let budget = Arc::new(crate::budget::ConnectionBudget::default());
    let mut profile = od_core::hosts::HostProfile::new("127.0.0.1".into());
    profile.best_connections = 6;
    // This hint must not suppress the actual probe when another resource supports Range.
    profile.ranges_supported = Some(false);
    profile.updated_at = 1;
    budget.restore_profiles(vec![profile]);
    let downloader = crate::Downloader::new(client().unwrap(), budget.clone());
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("learned.bin");
    let progress = Arc::new(Progress::default());
    downloader
        .download(
            &server.url,
            &destination,
            &DownloadOptions {
                adaptive: true,
                min_split: MIB / 8,
                ..Default::default()
            },
            progress.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(progress.target_connections.load(Ordering::Relaxed), 6);
    assert_eq!(
        budget.profile("127.0.0.1").unwrap().ranges_supported,
        Some(true)
    );
    assert!(server.stats.requests.load(Ordering::SeqCst) > 1);
    assert_content(&destination, 2 * MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_transfer_adds_connections_and_preserves_every_byte() {
    let server = TestServer::start(ServerConfig {
        size: 16 * MIB,
        per_connection_bps: Some(MIB / 2),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("adaptive.bin");
    let progress = Arc::new(Progress::default());
    let result = tokio::time::timeout(
        Duration::from_secs(45),
        download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                connections: 2,
                adaptive: true,
                max_connections: 6,
                min_split: MIB / 4,
                ..Default::default()
            },
            progress.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(result, Outcome::Completed { bytes, .. } if bytes == 16 * MIB));
    assert!(progress.target_connections.load(Ordering::Relaxed) > 2);
    assert!(server.stats.max_active_requests.load(Ordering::SeqCst) > 2);
    assert_eq!(progress.active_connections.load(Ordering::Relaxed), 0);
    assert_content(&destination, 16 * MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn congestion_retires_workers_without_abandoning_their_segments() {
    let server = TestServer::start(ServerConfig {
        size: 6 * MIB,
        per_connection_bps: Some(MIB),
        faulty: 1..2,
        fault: Fault::RateLimited,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("backoff.bin");
    let progress = Arc::new(Progress::default());
    tokio::time::timeout(
        Duration::from_secs(30),
        download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                connections: 4,
                adaptive: true,
                min_split: MIB / 4,
                ..Default::default()
            },
            progress.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(progress.target_connections.load(Ordering::Relaxed), 2);
    assert_eq!(progress.connection_feedback().cap_connections, Some(2));
    assert!(progress.connection_feedback().cap_until_unix_ms.is_some());
    assert_eq!(progress.active_connections.load(Ordering::Relaxed), 0);
    assert_content(&destination, 6 * MIB);
}

#[tokio::test]
async fn fixed_mode_does_not_adapt_on_a_retryable_probe_failure() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        faulty: 0..1,
        fault: Fault::Unavailable,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("fixed.bin");
    let progress = Arc::new(Progress::default());
    download(
        &client().unwrap(),
        &server.url,
        &destination,
        &options(4),
        progress.clone(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(progress.target_connections.load(Ordering::Relaxed), 4);
    assert_eq!(progress.connection_feedback().cap_connections, None);
    assert_content(&destination, MIB);
}

#[tokio::test]
async fn a_single_stream_stays_single_and_failed_probes_keep_feedback() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        accept_ranges: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("single.bin");
    let progress = Arc::new(Progress::default());
    let settings = DownloadOptions {
        adaptive: true,
        max_retries: 0,
        ..Default::default()
    };
    download(
        &client().unwrap(),
        &server.url,
        &destination,
        &settings,
        progress.clone(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(progress.target_connections.load(Ordering::Relaxed), 1);
    assert_eq!(progress.connection_feedback().ranges_supported, Some(false));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
    assert_content(&destination, MIB);
    let unavailable = TestServer::start(ServerConfig {
        faulty: 0..usize::MAX,
        fault: Fault::Unavailable,
        ..Default::default()
    })
    .await
    .unwrap();
    let progress = Arc::new(Progress::default());
    assert!(
        download(
            &client().unwrap(),
            &unavailable.url,
            &directory.path().join("failed.bin"),
            &settings,
            progress.clone(),
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(progress.connection_feedback().cap_connections, Some(2));
}
