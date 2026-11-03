use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_survives_restart_rejects_another_resource_and_then_resumes() {
    let size = 12 * MIB;
    let original = TestServer::start(ServerConfig {
        size,
        per_connection_bps: Some(MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let downloads = directory.path().join("downloads");
    let destination = downloads.join("refresh.bin");
    let mut child = daemon(directory.path()).await;
    let added = json(
        client(directory.path())
            .args([
                "add",
                original.url.as_str(),
                "--connections",
                "2",
                "--no-proxy",
                "--dir",
            ])
            .arg(&downloads)
            .args(["--name", "refresh.bin"]),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    wait_checkpoint(&sidecar(&destination, META_SUFFIX), MIB).await;
    json(client(directory.path()).args(["pause", &id])).await;
    let part = sidecar(&destination, od_http::download::PART_SUFFIX);
    let bytes = std::fs::read(&part).unwrap();
    let meta = std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap();
    let expired = TestServer::start(ServerConfig {
        size,
        faulty: 0..usize::MAX,
        fault: od_http::test_server::Fault::Forbidden,
        ..Default::default()
    })
    .await
    .unwrap();
    json(client(directory.path()).args(["refresh", &id, expired.url.as_str()])).await;
    let failed = wait_state(directory.path(), &id, "failed").await;
    assert_eq!(failed["task"]["error_code"], "address_expired");
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        meta
    );
    let mut wrong = TestServer::start(ServerConfig {
        size,
        etag: "\"not-the-same-resource\"".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    wrong.url.set_query(Some("token=acceptance-secret"));
    let refreshed =
        json(client(directory.path()).args(["refresh", &id, wrong.url.as_str(), "--paused"])).await;
    assert_eq!(refreshed["task"]["state"], "paused");
    stop(directory.path(), &mut child).await;
    let mut child = daemon(directory.path()).await;
    json(client(directory.path()).args(["resume", &id])).await;
    let failed = wait_state(directory.path(), &id, "failed").await;
    assert_eq!(failed["task"]["error_code"], "source_mismatch");
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        meta
    );
    let mut correct = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    correct.url.set_query(Some("token=acceptance-secret"));
    json(client(directory.path()).args(["refresh", &id, correct.url.as_str()])).await;
    wait_state(directory.path(), &id, "completed").await;
    assert!(!part.exists());
    assert!(!sidecar(&destination, META_SUFFIX).exists());
    let result = std::fs::read(&destination).unwrap();
    assert_eq!(result.len() as u64, size);
    assert!(
        result
            .iter()
            .enumerate()
            .all(|(offset, &byte)| byte == content_byte(offset as u64))
    );
    stop(directory.path(), &mut child).await;
}
