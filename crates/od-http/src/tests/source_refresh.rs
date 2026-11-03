use super::*;
use crate::segments::Segment;
use crate::storage::{ResumeMeta, sidecar};

fn partial(destination: &Path) -> (Vec<u8>, Vec<u8>) {
    let total = 4 * MIB;
    let mut data = vec![0; total as usize];
    crate::test_server::fill_content(0, &mut data[..MIB as usize]);
    std::fs::write(sidecar(destination, PART_SUFFIX), &data).unwrap();
    let meta = ResumeMeta {
        version: 1,
        url: "https://old.example.test/file?token=synthetic-old-secret".into(),
        total,
        etag: Some("\"v1\"".into()),
        last_modified: None,
        date: None,
        ftp: None,
        segments: vec![Segment {
            start: 0,
            done: MIB,
            end: total,
        }],
    };
    let bytes = serde_json::to_vec(&meta).unwrap();
    std::fs::write(sidecar(destination, META_SUFFIX), &bytes).unwrap();
    (data, bytes)
}

#[tokio::test]
async fn verified_new_source_continues_the_original_partial_download() {
    let server = TestServer::start(ServerConfig {
        size: 4 * MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("refreshed.bin");
    partial(&destination);
    let result = download(
        &client().unwrap(),
        &server.url,
        &destination,
        &DownloadOptions {
            source_refreshed: true,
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
    assert!(!sidecar(&destination, META_SUFFIX).exists());
}

#[tokio::test]
async fn mismatched_or_unverifiable_refresh_does_not_modify_partial_data() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("protected.bin");
    let (data, metadata) = partial(&destination);
    let base = ServerConfig {
        size: 4 * MIB,
        ..Default::default()
    };
    for config in [
        ServerConfig {
            size: 5 * MIB,
            ..base.clone()
        },
        ServerConfig {
            etag: "\"another-version\"".into(),
            ..base.clone()
        },
        ServerConfig {
            etag: String::new(),
            ..base.clone()
        },
        ServerConfig {
            accept_ranges: false,
            ..base
        },
    ] {
        let server = TestServer::start(config).await.unwrap();
        let result = download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                source_refreshed: true,
                ..options(4)
            },
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            result.unwrap_err().downcast_ref::<crate::TransferError>(),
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
    std::fs::write(sidecar(&destination, META_SUFFIX), b"corrupt checkpoint").unwrap();
    let server = TestServer::start(ServerConfig::default()).await.unwrap();
    assert!(
        download(
            &client().unwrap(),
            &server.url,
            &destination,
            &DownloadOptions {
                source_refreshed: true,
                ..options(4)
            },
            Arc::new(Progress::default()),
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
        data
    );
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        b"corrupt checkpoint"
    );
}

#[tokio::test]
async fn a_refreshed_task_without_partial_data_can_start_normally() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("new.bin");
    download(
        &client().unwrap(),
        &server.url,
        &destination,
        &DownloadOptions {
            source_refreshed: true,
            ..options(4)
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_content(&destination, 4096);
}
