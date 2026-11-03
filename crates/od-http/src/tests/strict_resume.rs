use super::*;
use crate::segments::Segment;
use crate::storage::{ResumeMeta, sidecar};

fn checkpoint(destination: &Path, source: &url::Url) -> (Vec<u8>, Vec<u8>) {
    let mut data = vec![0; (4 * MIB) as usize];
    crate::test_server::fill_content(0, &mut data[..MIB as usize]);
    let metadata = serde_json::to_vec(&ResumeMeta {
        version: 1,
        url: source.to_string(),
        total: 4 * MIB,
        etag: Some("\"v1\"".into()),
        last_modified: None,
        date: None,
        ftp: None,
        segments: vec![Segment {
            start: 0,
            done: MIB,
            end: 4 * MIB,
        }],
    })
    .unwrap();
    std::fs::write(sidecar(destination, PART_SUFFIX), &data).unwrap();
    std::fs::write(sidecar(destination, META_SUFFIX), &metadata).unwrap();
    (data, metadata)
}

#[tokio::test]
async fn explicitly_adopted_checkpoint_resumes_only_after_remote_validation() {
    let server = TestServer::start(ServerConfig {
        size: 4 * MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("adopted.bin");
    checkpoint(&destination, &server.url);
    let result = download(
        &client().unwrap(),
        &server.url,
        &destination,
        &DownloadOptions {
            resume_only: true,
            ..options(4)
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        Outcome::Completed {
            resumed_bytes: MIB,
            restarted: false,
            ..
        }
    ));
    assert_content(&destination, 4 * MIB);
}

#[tokio::test]
async fn adopted_data_is_preserved_for_changed_resources_and_missing_or_corrupt_checkpoints() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("protected.bin");
    let base = ServerConfig {
        size: 4 * MIB,
        ..Default::default()
    };
    for config in [
        ServerConfig {
            etag: "\"changed\"".into(),
            ..base.clone()
        },
        ServerConfig {
            etag: "W/\"v1\"".into(),
            ..base.clone()
        },
        ServerConfig {
            accept_ranges: false,
            ..base.clone()
        },
        ServerConfig {
            size: 5 * MIB,
            ..base.clone()
        },
    ] {
        let server = TestServer::start(config).await.unwrap();
        let (data, metadata) = checkpoint(&destination, &server.url);
        let error = download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                resume_only: true,
                ..options(4)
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
        assert_eq!(
            std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
            data
        );
        assert_eq!(
            std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
            metadata
        );
        assert!(!destination.exists());
    }
    let server = TestServer::start(base).await.unwrap();
    let (data, _) = checkpoint(&destination, &server.url);
    std::fs::write(sidecar(&destination, META_SUFFIX), b"corrupt checkpoint").unwrap();
    for remove_metadata in [false, true] {
        if remove_metadata {
            std::fs::remove_file(sidecar(&destination, META_SUFFIX)).unwrap();
        }
        assert!(
            download(
                &client().unwrap(),
                &server.url,
                &destination,
                &DownloadOptions {
                    resume_only: true,
                    ..options(4)
                },
                Arc::new(Progress::default()),
                CancellationToken::new()
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
            data
        );
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    }
    std::fs::remove_file(sidecar(&destination, PART_SUFFIX)).unwrap();
    assert!(
        download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                resume_only: true,
                ..options(4)
            },
            Arc::new(Progress::default()),
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert!(!sidecar(&destination, PART_SUFFIX).exists());
}
