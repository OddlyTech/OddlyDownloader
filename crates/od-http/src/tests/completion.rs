use super::*;
use od_core::checksum::{Checksum, ChecksumError};
use od_core::files::{RECEIPT_SUFFIX, sibling};

// Independently calculated with Python hashlib for the deterministic fixture.
const SHA256_4096: &str = "sha256:4da1499989ce357ea6001598a788378f3de3fe328aa435eee0ea45296022e1d6";

#[test]
fn old_download_options_load_without_a_required_checksum_or_origin_marker() {
    let options: DownloadOptions = serde_json::from_str(r#"{"connections":2}"#).unwrap();
    assert!(!options.resume_only);
    assert_eq!(options.replacement, None);
    assert_eq!(options.checksum, None);
    assert!(!options.mark_origin);
}

#[tokio::test]
async fn all_supported_checksums_are_verified_before_publication() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    for (index, checksum) in [
        "md5:a96668a4726ddc9fb8a10920f8e4b84e",
        "sha1:483c3ddc516dbac5f4822f28bbc5e58243c990ba",
        SHA256_4096,
    ]
    .into_iter()
    .enumerate()
    {
        let destination = directory.path().join(format!("file-{index}.bin"));
        download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                checksum: Some(checksum.parse().unwrap()),
                mark_origin: true,
                ..options(2)
            },
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_content(&destination, 4096);
        assert!(!sidecar(&destination, PART_SUFFIX).exists());
    }
}

#[tokio::test]
async fn checksum_mismatch_keeps_bytes_and_recovery_cannot_bypass_verification() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("file.bin");
    let wrong: Checksum = "md5:d41d8cd98f00b204e9800998ecf8427e".parse().unwrap();
    let mut configuration = DownloadOptions {
        checksum: Some(wrong.clone()),
        durable_completion: true,
        mark_origin: true,
        ..options(2)
    };
    let attempt = |configuration: DownloadOptions| {
        let server = &server;
        let destination = &destination;
        async move {
            download(
                &client().unwrap(),
                &server.url,
                destination,
                &configuration,
                Arc::new(Progress::default()),
                CancellationToken::new(),
            )
            .await
        }
    };
    let error = attempt(configuration.clone()).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ChecksumError>(),
        Some(ChecksumError::Mismatch)
    ));
    assert!(!destination.exists());
    assert_content(&sidecar(&destination, PART_SUFFIX), 4096);
    assert!(sidecar(&destination, META_SUFFIX).exists());
    assert!(!sibling(&destination, RECEIPT_SUFFIX).exists());
    configuration.checksum = Some(SHA256_4096.parse().unwrap());
    let outcome = attempt(configuration.clone()).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed {
            resumed_bytes: 4096,
            ..
        }
    ));
    assert_content(&destination, 4096);
    let requests = server.stats.requests.load(Ordering::SeqCst);
    configuration.checksum = Some(wrong);
    let error = attempt(configuration).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ChecksumError>(),
        Some(ChecksumError::Mismatch)
    ));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
    assert_content(&destination, 4096);
}

#[tokio::test]
async fn malformed_checksum_is_rejected_before_network_or_filesystem_mutation() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("file.bin");
    let error = download(
        &client().unwrap(),
        &server.url,
        &destination,
        &DownloadOptions {
            checksum: Some(Checksum {
                algorithm: od_core::checksum::HashAlgorithm::Sha256,
                value: "bad".into(),
            }),
            ..options(2)
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ChecksumError>(),
        Some(ChecksumError::Invalid)
    ));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}
