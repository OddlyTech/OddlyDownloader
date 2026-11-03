use super::*;
use crate::creation::{CreationChoice, ResponseNamePrompt};

struct NamingDriver(mpsc::UnboundedSender<(TaskId, ResolvedDestination)>);

impl TransferDriver for NamingDriver {
    fn transfer(
        &self,
        task: TaskRecord,
        _: watch::Sender<TransferProgress>,
        cancel: CancellationToken,
        resolver: DestinationResolver,
        _: TransferAccess,
    ) -> TransferFuture {
        let output = self.0.clone();
        Box::pin(async move {
            let destination = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(TransferOutcome::Cancelled),
                result = resolver.resolve_options("reply.zip".into()) => result?,
            };
            output
                .send((task.id, destination))
                .map_err(|_| TransferFailure::Io)?;
            cancel.cancelled().await;
            Ok(TransferOutcome::Cancelled)
        })
    }
}

fn naming_engine(
    directory: &Path,
) -> (
    Engine,
    mpsc::UnboundedReceiver<(TaskId, ResolvedDestination)>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        Engine::spawn(
            AppPaths::in_directory(directory).unwrap(),
            Arc::new(NamingDriver(sender)),
        )
        .unwrap(),
        receiver,
    )
}

fn input(directory: &Path, interactive: bool) -> NewTask {
    NewTask {
        interactive_name: interactive,
        source: "https://example.test/fetch?token=private".into(),
        save_dir: directory.to_owned(),
        file_name: None,
        category_id: None,
        options: None,
        headers: Default::default(),
        start: true,
    }
}

async fn added(handle: &EngineHandle, input: NewTask) -> TaskSnapshot {
    let Response::Task { task } = handle
        .execute(Command::AddTask { task: input })
        .await
        .unwrap()
    else {
        panic!("expected task")
    };
    *task
}

async fn prompt(events: &async_channel::Receiver<Event>) -> ResponseNamePrompt {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::ResponseNameRequested { prompt } = events.recv().await.unwrap() {
                return *prompt;
            }
        }
    })
    .await
    .unwrap()
}

fn choose(prompt: &ResponseNamePrompt, choice: Option<CreationChoice>) -> Command {
    Command::ChooseResponseName {
        id: prompt.id,
        nonce: prompt.nonce,
        choice,
        remember_numbering: false,
    }
}

async fn observation(
    receiver: &mut mpsc::UnboundedReceiver<(TaskId, ResolvedDestination)>,
) -> (TaskId, ResolvedDestination) {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn interactive_prompts_are_opt_in_replayed_after_snapshots_and_keep_other_commands_live() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("reply.zip"), b"original").unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let ordinary = engine.handle.subscribe().await.unwrap();
    let interactive = engine.handle.subscribe_interactive().await.unwrap();
    let task = added(&engine.handle, input(directory.path(), true)).await;
    let requested = prompt(&interactive).await;
    assert_eq!(requested.id, task.id);
    assert!(
        !serde_json::to_string(&requested)
            .unwrap()
            .contains("private")
    );
    let reconnected = engine.handle.subscribe_interactive().await.unwrap();
    assert!(
        matches!(reconnected.recv().await.unwrap(), Event::Snapshot { tasks, .. } if tasks.len() == 1)
    );
    let replayed = prompt(&reconnected).await;
    assert_eq!(requested, replayed);
    let info = tokio::time::timeout(
        Duration::from_secs(1),
        engine.handle.execute(Command::Info { id: task.id }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(info, Response::Task { task } if task.state == TaskState::Running));
    let mut stale = requested.clone();
    stale.nonce[0] ^= 1;
    assert_eq!(
        engine
            .handle
            .execute(choose(&stale, Some(CreationChoice::Number)))
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    assert!(outputs.try_recv().is_err());
    engine
        .handle
        .execute(choose(&requested, Some(CreationChoice::Number)))
        .await
        .unwrap();
    let (id, resolved) = observation(&mut outputs).await;
    assert_eq!(id, task.id);
    assert_eq!(resolved.path.file_name().unwrap(), "reply (1).zip");
    assert!(!resolved.resume_only && resolved.replacement.is_none());
    while let Ok(event) = ordinary.try_recv() {
        assert!(!matches!(
            event,
            Event::ResponseNameRequested { .. } | Event::ResponseNameEnded { .. }
        ));
    }
    assert_eq!(
        std::fs::read(directory.path().join("reply.zip")).unwrap(),
        b"original"
    );
    stop(engine).await;
}

#[tokio::test]
async fn cancellation_restart_and_shutdown_discard_only_the_matching_prompt() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("reply.zip"), b"original").unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let events = engine.handle.subscribe_interactive().await.unwrap();
    let task = added(&engine.handle, input(directory.path(), true)).await;
    let first = prompt(&events).await;
    let paused = engine.handle.execute(choose(&first, None)).await.unwrap();
    assert!(matches!(paused, Response::Task { task } if task.state == TaskState::Paused));
    engine
        .handle
        .execute(Command::Start { id: task.id })
        .await
        .unwrap();
    let second = prompt(&events).await;
    assert_ne!(first.nonce, second.nonce);
    assert_eq!(
        engine
            .handle
            .execute(choose(&first, Some(CreationChoice::Number)))
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    let paused = engine
        .handle
        .execute(Command::Pause { id: task.id })
        .await
        .unwrap();
    assert!(matches!(paused, Response::Task { task } if task.state == TaskState::Paused));
    engine
        .handle
        .execute(Command::Start { id: task.id })
        .await
        .unwrap();
    let _third = prompt(&events).await;
    tokio::time::timeout(Duration::from_secs(5), stop(engine))
        .await
        .unwrap();
    assert!(outputs.try_recv().is_err());
    assert_eq!(
        std::fs::read(directory.path().join("reply.zip")).unwrap(),
        b"original"
    );
}

#[tokio::test]
async fn losing_the_last_interactive_subscriber_numbers_pending_tasks_and_legacy_tasks_never_wait()
{
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("reply.zip"), b"original").unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let events = engine.handle.subscribe_interactive().await.unwrap();
    let interactive = added(&engine.handle, input(directory.path(), true)).await;
    prompt(&events).await;
    let legacy = added(&engine.handle, input(directory.path(), false)).await;
    let (id, resolved) = observation(&mut outputs).await;
    assert_eq!(id, legacy.id);
    assert_eq!(resolved.path.file_name().unwrap(), "reply (1).zip");
    drop(events);
    let (id, resolved) = observation(&mut outputs).await;
    assert_eq!(id, interactive.id);
    assert_eq!(resolved.path.file_name().unwrap(), "reply (2).zip");
    assert_eq!(
        std::fs::read(directory.path().join("reply.zip")).unwrap(),
        b"original"
    );
    stop(engine).await;
}

#[tokio::test]
async fn stale_overwrite_and_task_reuse_choices_are_refreshed_without_replaying_creation() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("reply.zip");
    std::fs::write(&destination, b"original").unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let events = engine.handle.subscribe_interactive().await.unwrap();
    let task = added(&engine.handle, input(directory.path(), true)).await;
    let first = prompt(&events).await;
    let overwrite = CreationChoice::Overwrite {
        original: first.conflict.overwrite.unwrap(),
        existing: None,
    };
    std::fs::write(&destination, b"changed original").unwrap();
    let Response::ResponseNamePending { prompt: second } = engine
        .handle
        .execute(choose(&first, Some(overwrite)))
        .await
        .unwrap()
    else {
        panic!("expected refreshed conflict")
    };
    assert_ne!(first.nonce, second.nonce);
    assert!(outputs.try_recv().is_err());
    assert_eq!(
        engine
            .handle
            .execute(choose(&first, Some(overwrite)))
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    let replacement = CreationChoice::Overwrite {
        original: second.conflict.overwrite.unwrap(),
        existing: None,
    };
    engine
        .handle
        .execute(choose(&second, Some(replacement)))
        .await
        .unwrap();
    let (id, resolved) = observation(&mut outputs).await;
    assert_eq!(id, task.id);
    assert_eq!(resolved.path, destination.canonicalize().unwrap());
    assert!(resolved.replacement.is_some());
    assert_eq!(std::fs::read(&destination).unwrap(), b"changed original");
    stop(engine).await;
}

#[tokio::test]
async fn reusing_a_paused_task_preserves_its_settings_and_removes_only_the_new_empty_task() {
    let directory = tempfile::tempdir().unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let mut original = input(directory.path(), false);
    original.file_name = Some("reply.zip".into());
    original.start = false;
    original.options = Some(TaskOptions {
        connections: Some(2),
        ..Default::default()
    });
    let old = added(&engine.handle, original).await;
    let events = engine.handle.subscribe_interactive().await.unwrap();
    let new = added(&engine.handle, input(directory.path(), true)).await;
    let first = prompt(&events).await;
    assert!(first.conflict.can_resume);
    let stale = CreationChoice::Resume {
        id: old.id,
        revision: old.revision + 1,
    };
    let Response::ResponseNamePending { prompt: current } = engine
        .handle
        .execute(choose(&first, Some(stale)))
        .await
        .unwrap()
    else {
        panic!("expected refreshed conflict")
    };
    let previous = current.conflict.existing_task.unwrap();
    let removed = engine
        .handle
        .execute(choose(
            &current,
            Some(CreationChoice::Resume {
                id: previous.id,
                revision: previous.revision,
            }),
        ))
        .await
        .unwrap();
    assert!(
        matches!(removed, Response::Task { task } if task.id == new.id && task.state == TaskState::Removed)
    );
    let (id, _) = observation(&mut outputs).await;
    assert_eq!(id, old.id);
    assert!(
        matches!(engine.handle.execute(Command::Info { id: old.id }).await.unwrap(), Response::Task { task } if task.options.connections == Some(2))
    );
    stop(engine).await;
}

#[tokio::test]
async fn concurrent_response_prompts_cannot_both_claim_the_same_replacement() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("reply.zip"), b"original").unwrap();
    let (engine, mut outputs) = naming_engine(directory.path());
    let events = engine.handle.subscribe_interactive().await.unwrap();
    let one = added(&engine.handle, input(directory.path(), true)).await;
    let first = prompt(&events).await;
    let two = added(&engine.handle, input(directory.path(), true)).await;
    let second = prompt(&events).await;
    assert_eq!(first.id, one.id);
    assert_eq!(second.id, two.id);
    let choice = CreationChoice::Overwrite {
        original: first.conflict.overwrite.unwrap(),
        existing: None,
    };
    engine
        .handle
        .execute(choose(&first, Some(choice)))
        .await
        .unwrap();
    let (id, first_destination) = observation(&mut outputs).await;
    assert_eq!(id, one.id);
    let Response::ResponseNamePending { prompt: refreshed } = engine
        .handle
        .execute(choose(&second, Some(choice)))
        .await
        .unwrap()
    else {
        panic!("expected conflict with the running replacement")
    };
    assert!(refreshed.conflict.overwrite.is_none());
    assert_eq!(refreshed.conflict.existing_task.unwrap().id, one.id);
    assert!(outputs.try_recv().is_err());
    engine
        .handle
        .execute(choose(&refreshed, Some(CreationChoice::Number)))
        .await
        .unwrap();
    let (id, second_destination) = observation(&mut outputs).await;
    assert_eq!(id, two.id);
    assert_ne!(first_destination.path, second_destination.path);
    assert!(first_destination.replacement.is_some());
    assert!(second_destination.replacement.is_none());
    assert_eq!(
        std::fs::read(directory.path().join("reply.zip")).unwrap(),
        b"original"
    );
    stop(engine).await;
}
