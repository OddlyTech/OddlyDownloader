use super::*;
use crate::Downloader;
use crate::budget::ConnectionBudget;

#[tokio::test]
async fn source_preview_releases_slow_responses_and_the_shared_budget() {
    let server = TestServer::start(ServerConfig {
        size: 64 * MIB,
        per_connection_bps: Some(1024),
        content_disposition: Some("attachment; filename*=UTF-8''%E6%8A%A5%E5%91%8A.zip".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let budget = Arc::new(ConnectionBudget::new(1, 1));
    let downloader = Downloader::new(client().unwrap(), budget.clone());
    for _ in 0..3 {
        let preview = tokio::time::timeout(
            Duration::from_secs(5),
            downloader.preview(&server.url, &options(1), CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(preview.file_name, "报告.zip");
        assert_eq!(preview.total_bytes, Some(64 * MIB));
        assert!(preview.supports_resume);
        let lease = tokio::time::timeout(
            Duration::from_secs(2),
            budget.acquire(&server.url, &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(lease);
    }
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 3);
    assert!(server.stats.body_bytes.load(Ordering::SeqCst) < 64 * MIB);
}

#[tokio::test]
async fn source_preview_requires_a_strong_validator_for_resume() {
    for (ranges, etag, expected) in [
        (true, "\"strong\"", true),
        (true, "W/\"weak\"", false),
        (true, "", false),
        (false, "\"strong\"", false),
    ] {
        let server = TestServer::start(ServerConfig {
            size: 1024,
            accept_ranges: ranges,
            etag: etag.into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let downloader = Downloader::new(client().unwrap(), Arc::default());
        let preview = downloader
            .preview(&server.url, &options(1), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(preview.supports_resume, expected);
        assert_eq!(preview.total_bytes, Some(1024));
    }
}

#[tokio::test]
async fn source_preview_uses_the_redirect_destination_and_rejects_invalid_ranges() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let server = TestServer::start(ServerConfig {
        size: 1024,
        content_type: "application/pdf".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut final_url = server.url.clone();
    final_url.set_path("/report");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = url::Url::parse(&format!(
        "http://{}/download?token=preview-private",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let redirect = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        loop {
            let mut buffer = [0; 1024];
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            received.extend_from_slice(&buffer[..count]);
            assert!(received.len() < 16 * 1024);
            if received.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        assert!(received.starts_with(b"GET "));
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {final_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let downloader = Downloader::new(client().unwrap(), Arc::default());
    let preview = downloader
        .preview(&source, &options(1), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.file_name, "report.pdf");
    assert!(!format!("{preview:?}").contains("preview-private"));
    redirect.await.unwrap();
    let malformed = TestServer::start(ServerConfig {
        size: 4096,
        faulty: 0..10,
        fault: Fault::ShortDeclaredRange,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(
        downloader
            .preview(&malformed.url, &options(1), CancellationToken::new())
            .await
            .is_err()
    );
}
