use super::*;
use od_core::creation::CreationChoice;
use od_core::model::TaskOptions;
use od_http::test_server::{ServerConfig, TestServer, fill_content};

#[tokio::test]
async fn remote_adoption_preserves_invalid_data_and_downloads_valid_checkpoint_bytes() {
    let size = 4 * 1024 * 1024;
    let server = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let (directory, service, client) = test_service().await;
    for valid in [false, true] {
        let name = if valid { "valid.bin" } else { "invalid.bin" };
        let destination = directory.path().join(name);
        let part = od_core::files::sibling(&destination, ".odpart");
        let meta = od_core::files::sibling(&destination, ".odpart.json");
        let mut data = vec![0; size as usize];
        fill_content(0, &mut data[..1024 * 1024]);
        let metadata = if valid {
            serde_json::to_vec(&serde_json::json!({
                "version": 1, "url": server.url.as_str(), "total": size, "etag": "\"v1\"",
                "last_modified": null, "segments": [{ "start": 0, "done": 1024 * 1024, "end": size }]
            })).unwrap()
        } else {
            b"broken checkpoint".to_vec()
        };
        std::fs::write(&part, &data).unwrap();
        std::fs::write(&meta, &metadata).unwrap();
        let input = NewTask {
            interactive_name: false,
            source: server.url.to_string(),
            file_name: Some(name.into()),
            options: Some(TaskOptions {
                no_proxy: true,
                ..Default::default()
            }),
            start: true,
            ..task(directory.path())
        };
        let Response::NameConflict { conflict } = client
            .execute(Command::CreateTask {
                task: input.clone(),
                choice: CreationChoice::Ask,
                remember_numbering: false,
            })
            .await
            .unwrap()
        else {
            panic!("expected a conflict")
        };
        assert!(conflict.can_resume && conflict.existing_task.is_none());
        let Response::Task { task: added } = client
            .execute(Command::CreateTask {
                task: input,
                choice: CreationChoice::ContinuePartial,
                remember_numbering: false,
            })
            .await
            .unwrap()
        else {
            panic!("expected an adopted task")
        };
        assert_eq!(added.file_name, name);
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let Response::Task { task } = client
                    .execute(Command::Info { id: added.id })
                    .await
                    .unwrap()
                else {
                    panic!("expected task info")
                };
                if matches!(task.state, TaskState::Completed | TaskState::Failed) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if valid {
            assert_eq!(result.state, TaskState::Completed);
            fill_content(0, &mut data);
            assert_eq!(std::fs::read(&destination).unwrap(), data);
            assert!(!part.exists() && !meta.exists());
        } else {
            assert_eq!(result.state, TaskState::Failed);
            assert_eq!(result.error_code.as_deref(), Some("source_mismatch"));
            assert_eq!(std::fs::read(&part).unwrap(), data);
            assert_eq!(std::fs::read(&meta).unwrap(), metadata);
            assert_eq!(
                server
                    .stats
                    .requests
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
        }
    }
    service.shutdown().await.unwrap();
}
