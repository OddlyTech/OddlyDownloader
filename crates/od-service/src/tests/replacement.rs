use super::*;
use od_core::creation::CreationChoice;
use od_core::model::TaskOptions;
use od_http::test_server::{ServerConfig, TestServer, fill_content};

#[tokio::test]
async fn remote_replacement_preserves_original_until_started_and_can_restart_after_explicit_file_deletion()
 {
    let size = 2 * 1024 * 1024;
    let server = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let (directory, service, client) = test_service().await;
    let destination = directory.path().join("replace.bin");
    std::fs::write(&destination, b"original").unwrap();
    let input = NewTask {
        interactive_name: false,
        source: server.url.to_string(),
        file_name: Some("replace.bin".into()),
        start: false,
        options: Some(TaskOptions {
            no_proxy: true,
            ..Default::default()
        }),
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
        panic!("expected conflict")
    };
    let Response::Task { task } = client
        .execute(Command::CreateTask {
            task: input,
            choice: CreationChoice::Overwrite {
                original: conflict.overwrite.unwrap(),
                existing: conflict.existing_task,
            },
            remember_numbering: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    assert_eq!(std::fs::read(&destination).unwrap(), b"original");
    let id = task.id;
    for run in 0..2 {
        client.execute(Command::Start { id }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let Response::Task { task } = client.execute(Command::Info { id }).await.unwrap()
                else {
                    panic!("expected info")
                };
                assert_ne!(task.state, TaskState::Failed, "{:?}", task.error_code);
                if task.state == TaskState::Completed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut expected = vec![0; size as usize];
        fill_content(0, &mut expected);
        assert_eq!(std::fs::read(&destination).unwrap(), expected);
        if run == 0 {
            client
                .execute(Command::Remove {
                    id,
                    delete_files: true,
                })
                .await
                .unwrap();
            assert!(!destination.exists());
            client.execute(Command::Restore { id }).await.unwrap();
        }
    }
    service.shutdown().await.unwrap();
}
