use super::*;
use od_core::files::replacement::{self, OriginalFile, Replacement};
use od_core::files::{RECEIPT_SUFFIX, sibling};

fn replacement_options(destination: &Path) -> DownloadOptions {
    DownloadOptions {
        durable_completion: true,
        replacement: Some(Replacement::new(OriginalFile::read(destination).unwrap()).unwrap()),
        ..options(1)
    }
}

async fn replace(
    server: &TestServer,
    destination: &Path,
    configuration: &DownloadOptions,
) -> anyhow::Result<Outcome> {
    download(
        &client().unwrap(),
        &server.url,
        destination,
        configuration,
        Arc::default(),
        CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn checksum_failure_preserves_original_and_a_successful_resume_publishes_the_replacement() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("replace.bin");
    std::fs::write(&destination, b"keep original until verified").unwrap();
    let mut configuration = replacement_options(&destination);
    configuration.checksum = Some("md5:d41d8cd98f00b204e9800998ecf8427e".parse().unwrap());
    let failure = replace(&server, &destination, &configuration)
        .await
        .unwrap_err();
    assert!(matches!(
        failure.downcast_ref::<od_core::checksum::ChecksumError>(),
        Some(od_core::checksum::ChecksumError::Mismatch)
    ));
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        b"keep original until verified"
    );
    assert_content(&sidecar(&destination, PART_SUFFIX), 4096);
    assert!(sibling(&destination, replacement::PROOF_SUFFIX).exists());
    assert!(!sibling(&destination, RECEIPT_SUFFIX).exists());
    configuration.checksum = Some(
        "sha256:4da1499989ce357ea6001598a788378f3de3fe328aa435eee0ea45296022e1d6"
            .parse()
            .unwrap(),
    );
    assert!(matches!(
        replace(&server, &destination, &configuration)
            .await
            .unwrap(),
        Outcome::Completed {
            resumed_bytes: 4096,
            ..
        }
    ));
    assert_content(&destination, 4096);
    let requests = server.stats.requests.load(Ordering::SeqCst);
    assert!(matches!(
        replace(&server, &destination, &configuration)
            .await
            .unwrap(),
        Outcome::Completed {
            resumed_bytes: 4096,
            ..
        }
    ));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
    let unrelated = DownloadOptions {
        replacement: Some(Replacement::new(configuration.replacement.unwrap().original).unwrap()),
        ..configuration.clone()
    };
    assert!(replace(&server, &destination, &unrelated).await.is_err());
    assert_content(&destination, 4096);
    od_core::files::acknowledge_completion(&destination, server.url.as_str()).unwrap();
    assert!(!sibling(&destination, replacement::PROOF_SUFFIX).exists());
    assert!(!sibling(&destination, RECEIPT_SUFFIX).exists());
}

#[tokio::test]
async fn cancellation_keeps_original_and_later_original_edits_prevent_resuming_the_overwrite() {
    let server = TestServer::start(ServerConfig {
        size: 8 * MIB,
        per_connection_bps: Some(4 * MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("replace.bin");
    std::fs::write(&destination, b"original").unwrap();
    let configuration = replacement_options(&destination);
    let client = client().unwrap();
    let progress = Arc::new(Progress::default());
    let cancel = CancellationToken::new();
    let transfer = download(
        &client,
        &server.url,
        &destination,
        &configuration,
        progress.clone(),
        cancel.clone(),
    );
    tokio::pin!(transfer);
    tokio::select! {
        result = &mut transfer => panic!("replacement ended before cancellation: {result:?}"),
        () = async {
            tokio::time::timeout(Duration::from_secs(15), async {
                while progress.completed.load(Ordering::SeqCst) < MIB {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }).await.unwrap();
        } => {}
    }
    assert_eq!(std::fs::read(&destination).unwrap(), b"original");
    cancel.cancel();
    assert!(matches!(transfer.await.unwrap(), Outcome::Cancelled { .. }));
    let partial = std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap();
    let metadata = std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap();
    std::fs::write(&destination, b"user changed original").unwrap();
    let requests = server.stats.requests.load(Ordering::SeqCst);
    assert!(
        replace(&server, &destination, &configuration)
            .await
            .is_err()
    );
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        b"user changed original"
    );
    assert_eq!(
        std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
        partial
    );
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        metadata
    );
}

#[tokio::test]
async fn durable_replacement_recovers_crashes_immediately_before_and_after_atomic_publication() {
    let size = 4096;
    let server = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    for (published, identical) in [(false, false), (true, false), (false, true), (true, true)] {
        let destination = directory
            .path()
            .join(format!("replace-{published}-{identical}.bin"));
        let mut bytes = vec![0; size as usize];
        crate::test_server::fill_content(0, &mut bytes);
        std::fs::write(
            &destination,
            if identical {
                bytes.clone()
            } else {
                vec![42; size as usize]
            },
        )
        .unwrap();
        let mut configuration = replacement_options(&destination);
        configuration.checksum = Some(
            "sha256:4da1499989ce357ea6001598a788378f3de3fe328aa435eee0ea45296022e1d6"
                .parse()
                .unwrap(),
        );
        let replacement = configuration.replacement.unwrap();
        replacement::prepare(&destination, replacement, &|| false).unwrap();
        let partial = sidecar(&destination, PART_SUFFIX);
        std::fs::write(&partial, &bytes).unwrap();
        std::fs::write(
            sidecar(&destination, META_SUFFIX),
            serde_json::to_vec(&serde_json::json!({
                "version": 1, "url": server.url.as_str(), "total": size, "etag": "\"v1\"",
                "segments": [{"start": 0, "done": size, "end": size}]
            }))
            .unwrap(),
        )
        .unwrap();
        let digest = od_core::checksum::inspect(&partial, configuration.checksum.as_ref()).unwrap();
        od_core::files::prepare_verified_replacement(
            &destination,
            server.url.as_str(),
            &digest,
            Some(replacement.id),
        )
        .unwrap();
        if published {
            std::fs::rename(&partial, &destination).unwrap();
        }
        let requests = server.stats.requests.load(Ordering::SeqCst);
        assert!(matches!(
            replace(&server, &destination, &configuration)
                .await
                .unwrap(),
            Outcome::Completed {
                resumed_bytes: 4096,
                ..
            }
        ));
        assert_content(&destination, size);
        assert!(!partial.exists());
        if published {
            assert_eq!(server.stats.requests.load(Ordering::SeqCst), requests);
        } else {
            assert!(server.stats.requests.load(Ordering::SeqCst) > requests);
        }
    }
}
