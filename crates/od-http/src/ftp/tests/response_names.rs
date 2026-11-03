use super::*;
use od_core::creation::CreationChoice;
use od_core::engine::{
    Engine, TransferDriver, TransferFailure, TransferFuture, TransferOutcome, TransferProgress,
};
use od_core::model::{NewTask, TaskRecord, TaskState};
use od_core::protocol::{Command, Event, Response};
use od_core::secrets::TransferAccess;
use od_core::settings::AppPaths;
use tokio::sync::watch;

struct Driver(Downloader);

impl TransferDriver for Driver {
    fn transfer(
        &self,
        task: TaskRecord,
        sink: watch::Sender<TransferProgress>,
        cancel: CancellationToken,
        resolver: DestinationResolver,
        _: TransferAccess,
    ) -> TransferFuture {
        let downloader = self.0.clone().with_destination_resolver(resolver);
        Box::pin(async move {
            let source = Url::parse(&task.source).map_err(|_| TransferFailure::Network)?;
            let progress = Arc::new(Progress::default());
            let configuration = DownloadOptions {
                durable_completion: true,
                resume_only: task.resume_only,
                replacement: task.replacement,
                ..options(1)
            };
            let outcome = downloader
                .download(
                    &source,
                    &task.destination(),
                    &configuration,
                    progress.clone(),
                    cancel,
                )
                .await
                .map_err(|_| TransferFailure::Io)?;
            sink.send_replace(TransferProgress {
                done: progress.completed.load(Ordering::SeqCst),
                total: Some(progress.total.load(Ordering::SeqCst)),
            });
            Ok(match outcome {
                Outcome::Completed { bytes, .. } => TransferOutcome::Completed { bytes },
                Outcome::Cancelled { .. } => TransferOutcome::Cancelled,
            })
        })
    }
}

#[tokio::test]
async fn ftp_and_ftps_apply_response_overwrite_and_strict_checkpoint_choices() {
    for secure in [false, true] {
        for resume in [false, true] {
            let (acceptor, trust) = tls();
            let size = 128 * 1024;
            let server = TestServer::start(Config {
                size,
                tls: secure.then_some(acceptor),
                ..Default::default()
            })
            .await
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let destination = directory.path().join("fixture.bin");
            if resume {
                let mut bytes = vec![0; size as usize];
                fill(0, &mut bytes[..(size / 2) as usize], 0);
                std::fs::write(sidecar(&destination, PART_SUFFIX), bytes).unwrap();
                let expected: od_core::checksum::Checksum =
                    format!("sha256:{}", checksum(size, 0)).parse().unwrap();
                std::fs::write(sidecar(&destination, META_SUFFIX), serde_json::to_vec(&serde_json::json!({
                    "version": 1, "url": server.url.as_str(), "total": size, "ftp": {"checksum": expected},
                    "segments": [{"start": 0, "done": size / 2, "end": size}]
                })).unwrap()).unwrap();
            } else {
                std::fs::write(&destination, b"original FTP file").unwrap();
            }
            let engine = Engine::spawn(
                AppPaths::in_directory(directory.path()).unwrap(),
                Arc::new(Driver(downloader().with_tls_config(trust))),
            )
            .unwrap();
            let events = engine.handle.subscribe_interactive().await.unwrap();
            let Response::Task { task } = engine
                .handle
                .execute(Command::AddTask {
                    task: NewTask {
                        interactive_name: true,
                        source: server.url.to_string(),
                        save_dir: directory.path().to_owned(),
                        file_name: None,
                        category_id: None,
                        options: None,
                        headers: Default::default(),
                        start: true,
                    },
                })
                .await
                .unwrap()
            else {
                panic!("expected task")
            };
            let prompt = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Event::ResponseNameRequested { prompt } = events.recv().await.unwrap() {
                        break prompt;
                    }
                }
            })
            .await
            .unwrap();
            let choice = if resume {
                assert!(prompt.conflict.can_resume);
                CreationChoice::ContinuePartial
            } else {
                assert_eq!(std::fs::read(&destination).unwrap(), b"original FTP file");
                CreationChoice::Overwrite {
                    original: prompt.conflict.overwrite.unwrap(),
                    existing: None,
                }
            };
            engine
                .handle
                .execute(Command::ChooseResponseName {
                    id: task.id,
                    nonce: prompt.nonce,
                    choice: Some(choice),
                    remember_numbering: false,
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let Response::Task { task: current } = engine
                        .handle
                        .execute(Command::Info { id: task.id })
                        .await
                        .unwrap()
                    else {
                        panic!("expected task")
                    };
                    assert_ne!(current.state, TaskState::Failed, "{:?}", current.error_code);
                    if current.state == TaskState::Completed {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_content(&destination, size);
            if resume {
                assert!(
                    server
                        .stats
                        .rest_offsets
                        .lock()
                        .unwrap()
                        .contains(&(size / 2))
                );
            }
            if secure {
                assert!(server.stats.tls_data.load(Ordering::SeqCst) > 0);
            }
            engine.handle.execute(Command::Shutdown).await.unwrap();
            tokio::task::spawn_blocking(move || engine.join())
                .await
                .unwrap()
                .unwrap();
        }
    }
}
