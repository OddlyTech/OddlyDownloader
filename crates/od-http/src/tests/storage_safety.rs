use super::*;
use od_core::files::{DestinationLease, RECEIPT_SUFFIX, sibling};
use od_core::model::Allocation;

#[tokio::test]
async fn managed_transfers_do_not_restart_over_another_sources_checkpoint() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("shared.bin");
    let part = sidecar(&destination, PART_SUFFIX);
    let meta = sidecar(&destination, META_SUFFIX);
    let original = vec![7u8; 4096];
    let mut checkpoint = saved_meta(&server, 4096, 2048);
    checkpoint["url"] = "https://other.example.test/file?token=private".into();
    let checkpoint = serde_json::to_vec(&checkpoint).unwrap();
    std::fs::write(&part, &original).unwrap();
    std::fs::write(&meta, &checkpoint).unwrap();
    let error = download(
        &client().unwrap(),
        &server.url,
        &destination,
        &DownloadOptions {
            durable_completion: true,
            ..options(2)
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::TransferError>(),
        Some(crate::TransferError::SourceMismatch)
    ));
    assert!(!format!("{error:#}").contains("private"));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(part).unwrap(), original);
    assert_eq!(std::fs::read(meta).unwrap(), checkpoint);
    assert!(!destination.exists());
}

#[tokio::test]
async fn a_destination_lease_prevents_a_second_transfer_before_network_or_file_writes() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("shared.bin");
    let guard = DestinationLease::acquire(&destination).unwrap();
    let error = run(&server, &destination, 2).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    assert!(!sidecar(&destination, PART_SUFFIX).exists());
    drop(guard);
    run(&server, &destination, 2).await.unwrap();
    assert_content(&destination, MIB);
}

#[tokio::test]
async fn full_allocation_and_completion_receipt_support_verified_recovery() {
    let server = TestServer::start(ServerConfig {
        size: 2 * MIB + 73,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("completed.bin");
    let client = client().unwrap();
    let options = DownloadOptions {
        allocation: Allocation::Full,
        durable_completion: true,
        ..options(2)
    };
    let first = download(
        &client,
        &server.url,
        &destination,
        &options,
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(matches!(first, Outcome::Completed { .. }));
    assert_content(&destination, 2 * MIB + 73);
    assert!(sibling(&destination, RECEIPT_SUFFIX).exists());
    let requests = server.stats.requests.load(Ordering::SeqCst);
    let recovered = download(
        &client,
        &server.url,
        &destination,
        &options,
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        matches!(recovered, Outcome::Completed { resumed_bytes, .. } if resumed_bytes == 2 * MIB + 73)
    );
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
    std::fs::write(&destination, vec![0; (2 * MIB + 73) as usize]).unwrap();
    let error = download(
        &client,
        &server.url,
        &destination,
        &options,
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::TransferError>(),
        Some(crate::TransferError::DestinationExists)
    ));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
}

#[tokio::test]
async fn a_hard_link_cannot_redirect_partial_file_writes_into_an_existing_file() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original.bin");
    std::fs::write(&original, b"unrelated data").unwrap();
    let destination = directory.path().join("download.bin");
    std::fs::hard_link(&original, sidecar(&destination, PART_SUFFIX)).unwrap();
    assert!(run(&server, &destination, 2).await.is_err());
    assert_eq!(std::fs::read(&original).unwrap(), b"unrelated data");
    assert!(!destination.exists());
}
