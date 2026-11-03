//! Representation consistency checks against deliberately incorrect servers.

use super::*;

const MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
const DATE: &str = "Wed, 21 Oct 2015 07:30:00 GMT";

#[tokio::test]
async fn unvalidated_responses_use_one_coherent_stream() {
    for etag in ["", "W/\"weak\"", "\"malformed tag\""] {
        let size = 4 * MIB;
        let server = TestServer::start(ServerConfig {
            size,
            etag: etag.to_owned(),
            per_connection_bps: Some(8 * MIB),
            faulty: 1..100,
            fault: Fault::ChangedBody,
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dest = directory.path().join("one-version.bin");
        let (outcome, _) = run(&server, &dest, 4).await.unwrap();
        assert_content(&dest, size);
        assert!(matches!(outcome, Outcome::Completed { ranged: false, .. }));
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn initial_response_must_cover_the_requested_range() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        unknown_length: true,
        faulty: 0..1,
        fault: Fault::ShortDeclaredRange,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("wrong-range.bin");
    assert!(run(&server, &dest, 1).await.is_err());
    assert!(!dest.exists());
    assert!(!sidecar(&dest, PART_SUFFIX).exists());
    assert!(!sidecar(&dest, META_SUFFIX).exists());
}

#[tokio::test]
async fn encoded_responses_are_not_published() {
    for accept_ranges in [true, false] {
        let server = TestServer::start(ServerConfig {
            size: 4096,
            accept_ranges,
            faulty: 0..100,
            fault: Fault::EncodedBody,
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dest = directory.path().join("wrong-coding.bin");
        assert!(run(&server, &dest, 1).await.is_err());
        assert!(!dest.exists());
        assert!(!sidecar(&dest, PART_SUFFIX).exists());
    }
}

#[tokio::test]
async fn unsafe_date_validators_do_not_combine_responses() {
    for (etag, modified, date) in [
        ("", MODIFIED, None),
        ("", MODIFIED, Some("invalid")),
        ("", MODIFIED, Some("Wed, 21 Oct 2015 07:28:30 GMT")),
        ("", "invalid", Some(DATE)),
        ("W/\"weak\"", MODIFIED, Some(DATE)),
        ("\"malformed tag\"", MODIFIED, Some(DATE)),
    ] {
        let size = 2 * MIB;
        let server = TestServer::start(ServerConfig {
            size,
            etag: etag.to_owned(),
            last_modified: Some(modified.to_owned()),
            date: date.map(str::to_owned),
            per_connection_bps: Some(8 * MIB),
            faulty: 1..100,
            fault: Fault::ChangedBody,
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dest = directory.path().join("unsafe-date.bin");
        let (outcome, _) = run(&server, &dest, 4).await.unwrap();
        assert_content(&dest, size);
        assert!(matches!(outcome, Outcome::Completed { ranged: false, .. }));
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
        assert_eq!(server.stats.if_range_requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn strong_date_validators_allow_parallel_ranges() {
    let size = 4 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        last_modified: Some(MODIFIED.to_owned()),
        date: Some(DATE.to_owned()),
        per_connection_bps: Some(8 * MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("strong-date.bin");
    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    assert_content(&dest, size);
    assert!(matches!(outcome, Outcome::Completed { ranged: true, .. }));
    assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn response_date_is_saved_and_supports_resume() {
    let size = 4 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        last_modified: Some(MODIFIED.to_owned()),
        date: Some(DATE.to_owned()),
        faulty: 0..1,
        fault: Fault::DropAfter(MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("date-resume.bin");
    let result = download(
        &client().unwrap(),
        &server.url,
        &dest,
        &DownloadOptions {
            connections: 1,
            max_retries: 0,
            ..Default::default()
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await;
    assert!(result.is_err());
    let meta = crate::storage::read_meta(&sidecar(&dest, META_SUFFIX)).unwrap();
    assert_eq!(meta.date.as_deref(), Some(DATE));
    assert_eq!(meta.last_modified.as_deref(), Some(MODIFIED));
    let saved = meta.segments.iter().map(|s| s.done - s.start).sum::<u64>();
    assert_eq!(saved, MIB);
    let (outcome, _) = run(&server, &dest, 1).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed { resumed_bytes, restarted: false, .. } if resumed_bytes == saved
    ));
    assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
    assert_content(&dest, size);
}

#[tokio::test]
async fn interrupted_unvalidated_streams_are_not_spliced_or_resumed() {
    let size = 2 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        faulty: 0..1,
        fault: Fault::DropAfter(300 * 1024),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("interrupted.bin");
    assert!(run(&server, &dest, 4).await.is_err());
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
    assert!(!dest.exists());
    assert!(!sidecar(&dest, META_SUFFIX).exists());
    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed {
            resumed_bytes: 0,
            restarted: true,
            ranged: false,
            ..
        }
    ));
    assert_content(&dest, size);
}

#[tokio::test]
async fn resume_probe_with_a_short_declared_range_restarts() {
    let size = 4096;
    let server = TestServer::start(ServerConfig {
        size,
        unknown_length: true,
        faulty: 0..1,
        fault: Fault::ShortDeclaredRange,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("short-resume.bin");
    let mut partial = vec![0_u8; size as usize];
    crate::test_server::fill_content(0, &mut partial[..size as usize / 2]);
    std::fs::write(sidecar(&dest, PART_SUFFIX), partial).unwrap();
    std::fs::write(
        sidecar(&dest, META_SUFFIX),
        serde_json::to_vec(&saved_meta(&server, size, size / 2)).unwrap(),
    )
    .unwrap();
    let (outcome, _) = run(&server, &dest, 1).await.unwrap();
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
async fn later_segments_cannot_switch_content_coding() {
    let mut server = TestServer::start(ServerConfig {
        size: 4 * MIB,
        per_connection_bps: Some(4 * MIB),
        faulty: 1..100,
        fault: Fault::EncodedBody,
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_query(Some("token=synthetic-secret"));
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("coding-switch.bin");
    let error = run(&server, &dest, 4).await.unwrap_err();
    assert!(!dest.exists());
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("identity"), "{diagnostic}");
    assert!(!diagnostic.contains("synthetic-secret"));
    assert!(!diagnostic.contains("http://"));
}

#[tokio::test]
async fn unvalidated_stream_never_writes_past_its_declared_size() {
    let size = 4096;
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        unknown_length: true,
        faulty: 0..1,
        fault: Fault::ExtraBody(1024),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let dest = directory.path().join("oversized.bin");
    let error = run(&server, &dest, 4).await.unwrap_err();
    assert!(format!("{error:#}").contains("expected length"));
    assert!(!dest.exists());
    assert!(!sidecar(&dest, META_SUFFIX).exists());
    assert!(
        std::fs::metadata(sidecar(&dest, PART_SUFFIX))
            .unwrap()
            .len()
            <= size
    );
}
