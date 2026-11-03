use super::*;
use crate::{Client, Service};
use od_core::creation::{CreationChoice, ResponseNamePrompt};
use od_core::engine::Engine;
use od_core::model::{NewTask, TaskId, TaskOptions, TaskSnapshot, TaskState};
use od_core::protocol::{Command, Event, Response};
use od_core::settings::AppPaths;
use od_http::test_server::{ServerConfig, TestServer, fill_content};
use od_platform::ipc::Endpoint;

async fn service() -> (tempfile::TempDir, Service, Client) {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let endpoint = Endpoint::for_directory(&paths.data_dir).unwrap();
    let driver = HttpDriver {
        budget: Arc::new(od_http::budget::ConnectionBudget::new(1, 1)),
    };
    let engine = Engine::spawn(paths, Arc::new(driver)).unwrap();
    let service = Service::with_engine(engine, endpoint.clone())
        .await
        .unwrap();
    (directory, service, Client::Remote(endpoint))
}

async fn add(client: &Client, directory: &std::path::Path, server: &TestServer) -> TaskId {
    let Response::Task { task } = client
        .execute(Command::AddTask {
            task: NewTask {
                interactive_name: true,
                source: server.url.to_string(),
                save_dir: directory.to_owned(),
                file_name: None,
                category_id: None,
                headers: Default::default(),
                start: true,
                options: Some(TaskOptions {
                    connections: Some(1),
                    no_proxy: true,
                    ..Default::default()
                }),
            },
        })
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    task.id
}

async fn prompt(events: &async_channel::Receiver<Event>) -> ResponseNamePrompt {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::ResponseNameRequested { prompt } = events.recv().await.unwrap() {
                return *prompt;
            }
        }
    })
    .await
    .unwrap()
}

async fn choose(client: &Client, prompt: &ResponseNamePrompt, choice: CreationChoice) {
    client
        .execute(Command::ChooseResponseName {
            id: prompt.id,
            nonce: prompt.nonce,
            choice: Some(choice),
            remember_numbering: false,
        })
        .await
        .unwrap();
}

async fn finished(client: &Client, id: TaskId) -> TaskSnapshot {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let Response::Task { task } = client.execute(Command::Info { id }).await.unwrap()
            else {
                panic!("expected task")
            };
            if matches!(task.state, TaskState::Completed | TaskState::Failed) {
                break *task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn response_numbering_and_overwrite_reuse_the_original_http_response_without_a_validator() {
    for overwrite in [false, true] {
        let size = 512 * 1024;
        let server = TestServer::start(ServerConfig {
            size,
            etag: String::new(),
            content_disposition: Some("attachment; filename=reply.bin".into()),
            subsequent_disposition: Some("attachment; filename=must-not-be-used.bin".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let (directory, service, client) = service().await;
        let original = directory.path().join("reply.bin");
        std::fs::write(&original, b"keep original").unwrap();
        let events = client.subscribe_interactive().await.unwrap();
        let id = add(&client, directory.path(), &server).await;
        let requested = prompt(&events).await;
        assert_eq!(requested.id, id);
        assert_eq!(std::fs::read(&original).unwrap(), b"keep original");
        assert!(!od_core::files::sibling(&original, ".odpart").exists());
        let selection = if overwrite {
            CreationChoice::Overwrite {
                original: requested.conflict.overwrite.unwrap(),
                existing: None,
            }
        } else {
            CreationChoice::Number
        };
        choose(&client, &requested, selection).await;
        let result = finished(&client, id).await;
        assert_eq!(
            result.state,
            TaskState::Completed,
            "{:?}",
            result.error_code
        );
        let expected_name = if overwrite {
            "reply.bin"
        } else {
            "reply (1).bin"
        };
        assert_eq!(result.file_name, expected_name);
        let mut expected = vec![0; size as usize];
        fill_content(0, &mut expected);
        assert_eq!(
            std::fs::read(directory.path().join(expected_name)).unwrap(),
            expected
        );
        if !overwrite {
            assert_eq!(std::fs::read(original).unwrap(), b"keep original");
        }
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
        service.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn response_checkpoint_adoption_releases_the_only_connection_and_preserves_invalid_data() {
    for valid in [false, true] {
        let size = 2 * 1024 * 1024;
        let server = TestServer::start(ServerConfig {
            size,
            content_disposition: Some("attachment; filename=checkpoint.bin".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let (directory, service, client) = service().await;
        let destination = directory.path().join("checkpoint.bin");
        let part = od_core::files::sibling(&destination, ".odpart");
        let meta = od_core::files::sibling(&destination, ".odpart.json");
        let mut bytes = vec![0; size as usize];
        fill_content(0, &mut bytes[..1024 * 1024]);
        let metadata = if valid {
            serde_json::to_vec(&serde_json::json!({
                "version": 1, "url": server.url.as_str(), "total": size, "etag": "\"v1\"",
                "segments": [{"start": 0, "done": 1024 * 1024, "end": size}]
            }))
            .unwrap()
        } else {
            b"invalid metadata".to_vec()
        };
        std::fs::write(&part, &bytes).unwrap();
        std::fs::write(&meta, &metadata).unwrap();
        let events = client.subscribe_interactive().await.unwrap();
        let id = add(&client, directory.path(), &server).await;
        let requested = prompt(&events).await;
        assert!(requested.conflict.can_resume);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        choose(&client, &requested, CreationChoice::ContinuePartial).await;
        let result = finished(&client, id).await;
        if valid {
            assert_eq!(
                result.state,
                TaskState::Completed,
                "{:?}",
                result.error_code
            );
            fill_content(0, &mut bytes);
            assert_eq!(std::fs::read(&destination).unwrap(), bytes);
            assert!(!part.exists() && !meta.exists());
            assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
        } else {
            assert_eq!(result.error_code.as_deref(), Some("source_mismatch"));
            assert_eq!(std::fs::read(&part).unwrap(), bytes);
            assert_eq!(std::fs::read(&meta).unwrap(), metadata);
            assert!(!destination.exists());
            assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
        }
        service.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn closing_a_remote_interactive_subscription_finishes_the_waiting_download_by_numbering() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        etag: String::new(),
        content_disposition: Some("attachment; filename=reply.bin".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let (directory, service, client) = service().await;
    std::fs::write(directory.path().join("reply.bin"), b"original").unwrap();
    let events = client.subscribe_interactive().await.unwrap();
    let id = add(&client, directory.path(), &server).await;
    prompt(&events).await;
    drop(events);
    let result = finished(&client, id).await;
    assert_eq!(result.state, TaskState::Completed);
    assert_eq!(result.file_name, "reply (1).bin");
    assert_eq!(
        std::fs::read(directory.path().join("reply.bin")).unwrap(),
        b"original"
    );
    service.shutdown().await.unwrap();
}
