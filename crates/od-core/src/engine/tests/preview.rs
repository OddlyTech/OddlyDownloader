use super::*;
use crate::preview::{ProbeRequest, SourcePreview};

struct SlowProbe {
    started: mpsc::UnboundedSender<()>,
    active: Arc<AtomicUsize>,
}

impl TransferDriver for SlowProbe {
    fn probe(&self, _: ProbeRequest, _: TransferAccess, _: CancellationToken) -> PreviewFuture {
        let started = self.started.clone();
        let active = self.active.clone();
        Box::pin(async move {
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            active.fetch_add(1, Ordering::SeqCst);
            let _guard = Guard(active);
            started.send(()).unwrap();
            std::future::pending::<Result<SourcePreview, TransferFailure>>().await
        })
    }

    fn transfer(
        &self,
        _: TaskRecord,
        _: watch::Sender<TransferProgress>,
        _: CancellationToken,
        _: DestinationResolver,
        _: TransferAccess,
    ) -> TransferFuture {
        panic!("source previews must not start a transfer");
    }
}

fn request() -> Command {
    Command::ProbeSource {
        request: ProbeRequest {
            source: "https://example.test/file?token=preview-private".into(),
            options: None,
            headers: Default::default(),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_previews_are_bounded_and_shutdown_does_not_wait_for_the_network() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (started, mut starts) = mpsc::unbounded_channel();
    let active = Arc::new(AtomicUsize::new(0));
    let engine = Engine::spawn(
        paths,
        Arc::new(SlowProbe {
            started,
            active: active.clone(),
        }),
    )
    .unwrap();
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let handle = engine.handle.clone();
        requests.spawn(async move { handle.execute(request()).await });
        tokio::time::timeout(Duration::from_secs(5), starts.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert!(matches!(
        engine.handle.execute(request()).await,
        Err(CommandError::Conflict)
    ));
    assert!(matches!(
        engine.handle.execute(Command::GetSettings).await,
        Ok(Response::Settings { .. })
    ));
    assert!(matches!(
        engine.handle.execute(Command::List { include_removed: true }).await,
        Ok(Response::Tasks { tasks }) if tasks.is_empty()
    ));
    tokio::time::timeout(Duration::from_secs(5), stop(engine))
        .await
        .unwrap();
    while let Some(result) = requests.join_next().await {
        assert!(matches!(result.unwrap(), Err(CommandError::Unavailable)));
    }
    assert_eq!(active.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoning_a_probe_releases_its_slot_without_creating_a_task() {
    let directory = tempfile::tempdir().unwrap();
    let (started, mut starts) = mpsc::unbounded_channel();
    let active = Arc::new(AtomicUsize::new(0));
    let engine = Engine::spawn(
        AppPaths::in_directory(directory.path()).unwrap(),
        Arc::new(SlowProbe {
            started,
            active: active.clone(),
        }),
    )
    .unwrap();
    let handle = engine.handle.clone();
    let request = tokio::spawn(async move { handle.execute(request()).await });
    tokio::time::timeout(Duration::from_secs(5), starts.recv())
        .await
        .unwrap()
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        while active.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop(engine).await;
}
