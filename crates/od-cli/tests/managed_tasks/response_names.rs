use super::*;

fn verify(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert!(
        data.iter()
            .enumerate()
            .all(|(i, &byte)| byte == content_byte(i as u64))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_names_avoid_collisions_keep_manual_names_and_reuse_single_streams() {
    let server = TestServer::start(ServerConfig {
        size: 64 * 1024,
        etag: String::new(),
        date: None,
        content_disposition: Some(
            "attachment; filename=plain.zip; filename*=UTF-8''%E6%8A%A5%E5%91%8A.zip".into(),
        ),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    std::fs::write(downloads.join("报告.zip"), b"existing").unwrap();
    std::fs::write(downloads.join("报告 (1).zip.odpart"), b"partial").unwrap();
    let mut child = daemon(&profile).await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let added = json(
            client(&profile)
                .args([
                    "add",
                    server.url.as_str(),
                    "--no-proxy",
                    "--queued",
                    "--dir",
                ])
                .arg(&downloads),
        )
        .await;
        ids.push(added["task"]["id"].as_i64().unwrap().to_string());
    }
    let added = json(
        client(&profile)
            .args([
                "add",
                server.url.as_str(),
                "--name",
                "manual.bin",
                "--no-proxy",
                "--queued",
                "--dir",
            ])
            .arg(&downloads),
    )
    .await;
    let manual_id = added["task"]["id"].as_i64().unwrap().to_string();
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    json(client(&profile).arg("/s")).await;
    let mut names = Vec::new();
    for id in &ids {
        let completed = wait_state(&profile, id, "completed").await;
        assert_eq!(completed["task"]["category_id"], 1);
        names.push(completed["task"]["file_name"].as_str().unwrap().to_owned());
    }
    names.sort();
    assert_eq!(names, ["报告 (2).zip", "报告 (3).zip"]);
    let manual = wait_state(&profile, &manual_id, "completed").await;
    assert_eq!(manual["task"]["file_name"], "manual.bin");
    // No HEAD or second probe may replace an unvalidated single response.
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 3);
    for name in names.iter().map(String::as_str).chain(["manual.bin"]) {
        verify(&downloads.join(name), 64 * 1024);
    }
    assert_eq!(
        std::fs::read(downloads.join("报告.zip")).unwrap(),
        b"existing"
    );
    assert_eq!(
        std::fs::read(downloads.join("报告 (1).zip.odpart")).unwrap(),
        b"partial"
    );
    assert!(!downloads.join("file.bin.odpart").exists());
    stop(&profile, &mut child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolved_names_survive_restart_and_changed_response_headers() {
    let server = TestServer::start(ServerConfig {
        size: 8 * MIB,
        per_connection_bps: Some(2 * MIB),
        content_disposition: Some("attachment; filename=original.zip".into()),
        subsequent_disposition: Some("attachment; filename=changed.pdf".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&profile).await;
    let added = json(
        client(&profile)
            .args([
                "add",
                server.url.as_str(),
                "--connections",
                "1",
                "--no-proxy",
                "--dir",
            ])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let dest = downloads.join("original.zip");
    wait_checkpoint(&sidecar(&dest, META_SUFFIX), 2 * MIB).await;
    let paused = json(client(&profile).args(["pause", &id])).await;
    assert_eq!(paused["task"]["file_name"], "original.zip");
    stop(&profile, &mut child).await;
    let mut child = daemon(&profile).await;
    json(client(&profile).args(["resume", &id])).await;
    let completed = wait_state(&profile, &id, "completed").await;
    assert_eq!(completed["task"]["file_name"], "original.zip");
    assert_eq!(completed["task"]["category_id"], 1);
    assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
    verify(&dest, 8 * MIB);
    assert!(!downloads.join("changed.pdf").exists());
    assert!(!downloads.join("file.bin.odpart").exists());
    stop(&profile, &mut child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirect_names_use_the_final_url_and_mime_without_query_parameters() {
    use tokio::net::TcpListener;
    let mut server = TestServer::start(ServerConfig {
        size: 4096,
        content_type: "application/pdf".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_path("/中文");
    server.url.set_query(Some("token=acceptance-secret"));
    let redirect = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!(
        "http://{}/start?token=acceptance-secret",
        redirect.local_addr().unwrap()
    );
    let target = server.url.clone();
    let redirect_task = tokio::spawn(async move {
        let (mut socket, _) = redirect.accept().await.unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() < 16 * 1024);
        }
        assert!(request.starts_with(b"GET /start?"));
        socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&profile).await;
    let added = json(
        client(&profile)
            .args(["add", &source, "--connections", "1", "--no-proxy", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let completed = wait_state(&profile, &id, "completed").await;
    assert_eq!(completed["task"]["file_name"], "中文.pdf");
    assert_eq!(completed["task"]["category_id"], 4);
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
    verify(&downloads.join("中文.pdf"), 4096);
    redirect_task.await.unwrap();
    stop(&profile, &mut child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_naming_must_acquire_the_actual_destination_lease() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        content_disposition: Some("attachment; filename=busy.zip".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    let lease = od_core::files::DestinationLease::acquire(&downloads.join("busy.zip")).unwrap();
    let mut child = daemon(&profile).await;
    let added = json(
        client(&profile)
            .args(["add", server.url.as_str(), "--no-proxy", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let failed = wait_state(&profile, &id, "failed").await;
    assert_eq!(failed["task"]["error_code"], "destination_busy");
    assert!(!downloads.join("busy.zip.odpart").exists());
    drop(lease);
    // A different profile can leave its partial data after releasing the lease.
    let part = downloads.join("busy.zip.odpart");
    let meta = downloads.join("busy.zip.odpart.json");
    let original = vec![7u8; 4096];
    let checkpoint = serde_json::to_vec(&serde_json::json!({
        "url": "https://other.example.test/file?token=acceptance-secret",
        "total": 4096, "etag": "\"v1\"",
        "segments": [{"start": 0, "done": 2048, "end": 4096}]
    }))
    .unwrap();
    std::fs::write(&part, &original).unwrap();
    std::fs::write(&meta, &checkpoint).unwrap();
    json(client(&profile).args(["resume", &id])).await;
    let failed = wait_state(&profile, &id, "failed").await;
    assert_eq!(failed["task"]["error_code"], "source_mismatch");
    assert_eq!(std::fs::read(&part).unwrap(), original);
    assert_eq!(std::fs::read(&meta).unwrap(), checkpoint);
    std::fs::remove_file(part).unwrap();
    std::fs::remove_file(meta).unwrap();
    json(client(&profile).args(["resume", &id])).await;
    wait_state(&profile, &id, "completed").await;
    verify(&downloads.join("busy.zip"), 4096);
    stop(&profile, &mut child).await;
}
