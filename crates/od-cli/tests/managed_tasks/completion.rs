use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_checksums_survive_restart_and_failed_verification_keeps_partial_bytes() {
    let mut server = TestServer::start(ServerConfig {
        size: 65536,
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_query(Some("token=acceptance-secret"));
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&profile).await;
    let mut tasks = Vec::new();
    // Independent Python hashlib values for the deterministic 64 KiB resource.
    for (name, checksum) in [
        ("md5.bin", "md5:aaf6de2a7e62a1242f8c96e5227c8c5d"),
        ("sha1.bin", "sha1:b7718a227bd5eff7b05111484032235082710789"),
        (
            "sha256.bin",
            "sha256:5ec8c19e69eb802459a09ffcf772ab0de521d38f571d9fb992d50b45da46a392",
        ),
    ] {
        let added = json(
            client(&profile)
                .args([
                    "add",
                    server.url.as_str(),
                    "--queued",
                    "--no-proxy",
                    "--dir",
                ])
                .arg(&downloads)
                .args(["--name", name, "--checksum", checksum]),
        )
        .await;
        tasks.push((
            added["task"]["id"].as_i64().unwrap().to_string(),
            name,
            checksum,
        ));
    }
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    stop(&profile, &mut child).await;
    let mut child = daemon(&profile).await;
    for (id, _, checksum) in &tasks {
        let info = json(client(&profile).args(["info", id])).await;
        assert_eq!(
            info["task"]["options"]["checksum"]["value"],
            checksum.split_once(':').unwrap().1
        );
        json(client(&profile).args(["resume", id])).await;
    }
    for (id, name, _) in &tasks {
        wait_state(&profile, id, "completed").await;
        let path = downloads.join(name);
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), 65536);
        assert!(
            data.iter()
                .enumerate()
                .all(|(offset, byte)| *byte == content_byte(offset as u64))
        );
        #[cfg(windows)]
        {
            let mut marker = path.into_os_string();
            marker.push(":Zone.Identifier");
            let marker = std::fs::read_to_string(marker).unwrap();
            assert!(marker.contains("ZoneId=3"));
            assert!(!marker.contains("acceptance-secret"));
        }
    }
    let failed = json(
        client(&profile)
            .args(["add", server.url.as_str(), "--no-proxy", "--dir"])
            .arg(&downloads)
            .args([
                "--name",
                "mismatch.bin",
                "--checksum",
                "md5:d41d8cd98f00b204e9800998ecf8427e",
            ]),
    )
    .await;
    let id = failed["task"]["id"].as_i64().unwrap().to_string();
    let failed = wait_state(&profile, &id, "failed").await;
    assert_eq!(failed["task"]["error_code"], "checksum_mismatch");
    assert!(!downloads.join("mismatch.bin").exists());
    assert_eq!(
        std::fs::metadata(downloads.join("mismatch.bin.odpart"))
            .unwrap()
            .len(),
        65536
    );
    assert!(downloads.join("mismatch.bin.odpart.json").exists());
    let invalid = client(&profile)
        .args(["add", server.url.as_str(), "--checksum", "sha256:bad"])
        .output()
        .await
        .unwrap();
    assert!(!invalid.status.success());
    stop(&profile, &mut child).await;
}
