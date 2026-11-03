use std::sync::Arc;
use std::time::Duration;

use od_core::engine::Engine;
use od_core::model::{NewTask, TaskState};
use od_core::protocol::{Command, CommandEnvelope, CommandError, Event, ReplyEnvelope, Response};
use od_core::settings::AppPaths;
use od_platform::ipc::{self, Endpoint};

use super::{Client, HttpDriver, Service};

mod adoption;
mod replacement;

#[tokio::test]
async fn unsupported_interactive_subscription_is_reported_without_an_automatic_reconnect() {
    use od_core::frontend::FrontendEvent;
    use tokio::io::AsyncReadExt as _;
    let directory = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::for_directory(directory.path()).unwrap();
    let mut listener = ipc::Listener::bind(&endpoint).await.unwrap();
    let frontend = Client::Remote(endpoint).frontend();
    let server = async {
        let mut stream = listener.accept().await.unwrap();
        let packet = ipc::read_packet(&mut stream, ipc::MAX_COMMAND_BYTES)
            .await
            .unwrap();
        let request: CommandEnvelope = serde_json::from_slice(&packet).unwrap();
        assert!(matches!(request.command, Command::SubscribeInteractive));
        let reply = ReplyEnvelope {
            v: od_core::PROTOCOL_VERSION,
            result: Err(CommandError::InvalidRequest),
        };
        ipc::write_packet(
            &mut stream,
            &serde_json::to_vec(&reply).unwrap(),
            ipc::MAX_REPLY_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 0);
    };
    let client = async {
        let event = tokio::time::timeout(Duration::from_secs(5), frontend.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, FrontendEvent::Incompatible));
    };
    tokio::join!(server, client);
    assert!(
        tokio::time::timeout(Duration::from_millis(750), listener.accept())
            .await
            .is_err()
    );
    drop(frontend);
}

async fn test_service() -> (tempfile::TempDir, Service, Client) {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let endpoint = Endpoint::for_directory(&paths.data_dir).unwrap();
    let engine = Engine::spawn(paths, Arc::new(HttpDriver::default())).unwrap();
    let service = Service::with_engine(engine, endpoint.clone())
        .await
        .unwrap();
    (directory, service, Client::Remote(endpoint))
}

fn task(directory: &std::path::Path) -> NewTask {
    NewTask {
        interactive_name: false,
        category_id: None,
        source: "https://example.test/file.bin?token=private-value".into(),
        save_dir: directory.to_owned(),
        file_name: None,
        options: None,
        headers: Default::default(),
        start: false,
    }
}

#[tokio::test]
async fn remote_source_preview_uses_settings_and_transient_headers_without_adding_tasks() {
    use od_core::preview::ProbeRequest;
    use od_http::test_server::{ServerConfig, TestServer};
    let headers = serde_json::from_str(r#"{"Cookie":"preview-session-private"}"#).unwrap();
    let server = TestServer::start(ServerConfig {
        size: 32 * 1024 * 1024,
        per_connection_bps: Some(1024),
        required_headers: headers,
        content_disposition: Some("attachment; filename=report.zip".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let (directory, service, client) = test_service().await;
    let settings = od_core::settings::Settings {
        proxy: od_core::proxy::ProxyConfig::Direct,
        ..Default::default()
    };
    client
        .execute(Command::UpdateSettings { settings })
        .await
        .unwrap();
    let events = client.subscribe().await.unwrap();
    assert!(matches!(next(&events).await, Event::Snapshot { .. }));
    let before = std::fs::read_dir(directory.path()).unwrap().count();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.execute(Command::ProbeSource {
            request: ProbeRequest {
                source: format!("{}?token=preview-source-private", server.url),
                options: None,
                headers: serde_json::from_str(r#"{"Cookie":"preview-session-private"}"#).unwrap(),
            },
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!format!("{result:?}").contains("private"));
    let Response::SourcePreview { preview } = result else {
        panic!("missing source preview");
    };
    assert_eq!(preview.file_name, "report.zip");
    assert_eq!(preview.total_bytes, Some(32 * 1024 * 1024));
    assert!(preview.supports_resume);
    assert!(matches!(
        client.execute(Command::List { include_removed: true }).await.unwrap(),
        Response::Tasks { tasks } if tasks.is_empty()
    ));
    assert!(events.try_recv().is_err());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), before);
    let mut invalid = task(directory.path());
    invalid.category_id = Some(9999);
    let error = client
        .execute(Command::AddTask { task: invalid })
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CommandError>(),
        Some(CommandError::InvalidRequest)
    ));
    service.shutdown().await.unwrap();
}

async fn next(events: &async_channel::Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn remote_subscription_starts_with_snapshot_and_streams_redacted_changes() {
    let (directory, service, client) = test_service().await;
    let events = client.subscribe().await.unwrap();
    assert!(matches!(next(&events).await, Event::Snapshot { tasks, .. } if tasks.is_empty()));
    let Response::Task { task } = client
        .execute(Command::AddTask {
            task: task(directory.path()),
        })
        .await
        .unwrap()
    else {
        panic!("missing task");
    };
    assert_eq!(task.state, TaskState::Paused);
    assert!(!task.source.contains("private-value"));
    assert!(
        matches!(next(&events).await, Event::TaskAdded { task: observed } if observed.id == task.id && !observed.source.contains("private-value"))
    );
    client.execute(Command::ShowWindow).await.unwrap();
    assert!(matches!(next(&events).await, Event::ShowWindow));
    client
        .execute(Command::Remove {
            id: task.id,
            delete_files: false,
        })
        .await
        .unwrap();
    assert!(
        matches!(next(&events).await, Event::TaskChanged { task } if task.state == TaskState::Removed)
    );
    client.execute(Command::Shutdown).await.unwrap();
    assert!(matches!(
        next(&events).await,
        Event::EngineStopped { clean: true }
    ));
    service.wait().await.unwrap();
}

#[tokio::test]
async fn subscription_disconnect_releases_its_slot_and_reconnect_returns_current_state() {
    let (directory, service, client) = test_service().await;
    for _ in 0..12 {
        let subscription = client.subscribe().await.unwrap();
        assert!(matches!(next(&subscription).await, Event::Snapshot { .. }));
        drop(subscription);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    client
        .execute(Command::AddTask {
            task: task(directory.path()),
        })
        .await
        .unwrap();
    let events = client.subscribe().await.unwrap();
    assert!(matches!(next(&events).await, Event::Snapshot { tasks, .. } if tasks.len() == 1));
    drop(events);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn transport_rejects_incompatible_commands_without_running_them() {
    let (directory, service, client) = test_service().await;
    let Client::Remote(endpoint) = &client else {
        unreachable!();
    };
    let mut stream = endpoint.connect().await.unwrap();
    let request = serde_json::to_vec(&CommandEnvelope {
        v: od_core::PROTOCOL_VERSION + 1,
        command: Command::AddTask {
            task: task(directory.path()),
        },
    })
    .unwrap();
    ipc::write_packet(&mut stream, &request, ipc::MAX_COMMAND_BYTES)
        .await
        .unwrap();
    let reply: ReplyEnvelope = serde_json::from_slice(
        &ipc::read_packet(&mut stream, ipc::MAX_REPLY_BYTES)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(reply.result, Err(CommandError::Version)));
    drop(stream);
    assert!(
        matches!(client.execute(Command::List { include_removed: true }).await.unwrap(), Response::Tasks { tasks } if tasks.is_empty())
    );
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn frontend_correlates_results_without_a_gui_runtime() {
    use od_core::frontend::{FrontendEvent, FrontendRequest};
    let (directory, service, client) = test_service().await;
    let frontend = client.frontend();
    let first = tokio::time::timeout(Duration::from_secs(5), frontend.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        first,
        FrontendEvent::Engine(Event::Snapshot { .. })
    ));
    frontend
        .requests
        .send(FrontendRequest {
            id: 17,
            command: Command::AddTask {
                task: task(directory.path()),
            },
        })
        .await
        .unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), frontend.events.recv())
            .await
            .unwrap()
            .unwrap();
        if let FrontendEvent::Reply { id, result } = message {
            assert_eq!(id, 17);
            assert!(matches!(result.unwrap(), Response::Task { .. }));
            break;
        }
    }
    drop(frontend);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn slow_frontend_recovers_a_full_snapshot_without_replaying_commands() {
    use od_core::frontend::FrontendEvent;
    let (directory, service, _) = test_service().await;
    let client = service.client();
    let frontend = client.frontend();
    assert!(matches!(
        frontend.events.recv().await.unwrap(),
        FrontendEvent::Engine(Event::Snapshot { .. })
    ));
    // Saturate both bounded queues while deliberately not consuming GUI events.
    for _ in 0..300 {
        client.execute(Command::ShowWindow).await.unwrap();
    }
    client
        .execute(Command::AddTask {
            task: task(directory.path()),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut disconnected = false;
        loop {
            match frontend.events.recv().await.unwrap() {
                FrontendEvent::Disconnected => disconnected = true,
                FrontendEvent::Engine(Event::Snapshot { tasks, .. }) if disconnected => {
                    assert_eq!(tasks.len(), 1);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    drop(frontend);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn desktop_attaches_to_daemon_and_forwards_without_taking_a_second_database_lock() {
    use super::desktop::{DesktopSession, DesktopStartup};
    let (directory, service, client) = test_service().await;
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    client
        .execute(Command::AddTask {
            task: task(directory.path()),
        })
        .await
        .unwrap();
    let DesktopStartup::Primary(desktop) = DesktopSession::open(paths.clone()).await.unwrap()
    else {
        panic!("expected primary desktop");
    };
    let events = desktop.client.subscribe().await.unwrap();
    assert!(matches!(next(&events).await, Event::Snapshot { tasks, .. } if tasks.len() == 1));
    let DesktopStartup::Existing(second) = DesktopSession::open(paths.clone()).await.unwrap()
    else {
        panic!("opened a second desktop");
    };
    second.execute(Command::ShowWindow).await.unwrap();
    assert!(matches!(next(&events).await, Event::ShowWindow));
    drop(events);
    desktop.finish().await.unwrap();
    assert!(
        matches!(client.execute(Command::List { include_removed: true }).await.unwrap(), Response::Tasks { tasks } if tasks.len() == 1)
    );
    let DesktopStartup::Primary(reopened) = DesktopSession::open(paths).await.unwrap() else {
        panic!("desktop lease was not released");
    };
    reopened.finish().await.unwrap();
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn desktop_owns_a_new_engine_until_graceful_finish() {
    use super::desktop::{DesktopSession, DesktopStartup};
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let DesktopStartup::Primary(desktop) = DesktopSession::open(paths.clone()).await.unwrap()
    else {
        panic!("expected primary desktop");
    };
    desktop
        .client
        .execute(Command::AddTask {
            task: task(directory.path()),
        })
        .await
        .unwrap();
    desktop.finish().await.unwrap();
    let DesktopStartup::Primary(reopened) = DesktopSession::open(paths).await.unwrap() else {
        panic!("lease was not released");
    };
    assert!(
        matches!(reopened.client.execute(Command::List { include_removed: true }).await.unwrap(), Response::Tasks { tasks } if tasks.len() == 1)
    );
    reopened.finish().await.unwrap();
}
