//! Move only protocol values between the Tokio service and the GUI executor.

use std::time::Duration;

use od_core::frontend::{Frontend, FrontendEvent};
use od_core::protocol::{CommandError, Event};

use crate::Client;

pub(crate) fn attach(client: Client) -> Frontend {
    let (frontend, port) = od_core::frontend::channel();
    let event_client = client.clone();
    let events = port.events.clone();
    tokio::spawn(async move {
        loop {
            if events.is_closed() {
                break;
            }
            let subscription = tokio::select! {
                _ = events.closed() => break,
                result = event_client.subscribe_interactive() => result,
            };
            if subscription.as_ref().err().is_some_and(|error| {
                matches!(
                    error.downcast_ref::<CommandError>(),
                    Some(CommandError::Version | CommandError::InvalidRequest)
                )
            }) {
                let _ = events.send(FrontendEvent::Incompatible).await;
                return;
            }
            if let Ok(subscription) = subscription {
                loop {
                    let event = tokio::select! {
                        _ = events.closed() => return,
                        event = subscription.recv() => match event { Ok(event) => event, Err(_) => break },
                    };
                    let stopped = matches!(event, Event::EngineStopped { .. });
                    if events.send(FrontendEvent::Engine(event)).await.is_err() || stopped {
                        return;
                    }
                }
            }
            if events.send(FrontendEvent::Disconnected).await.is_err() {
                break;
            }
            tokio::select! {
                _ = events.closed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        }
    });
    tokio::spawn(async move {
        let mut commands = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = port.events.closed() => break,
                request = port.requests.recv(), if commands.len() < 16 => {
                    let Ok(request) = request else { break; };
                    let client = client.clone();
                    commands.spawn(async move {
                        let result = client.execute(request.command).await.map_err(|error| {
                            error.downcast_ref::<CommandError>().copied().unwrap_or(CommandError::Unavailable)
                        });
                        FrontendEvent::Reply { id: request.id, result }
                    });
                }
                Some(result) = commands.join_next(), if !commands.is_empty() => {
                    match result {
                        Ok(event) => if port.events.send(event).await.is_err() { break; },
                        Err(_) => { let _ = port.events.send(FrontendEvent::Disconnected).await; break; }
                    }
                }
            }
        }
        commands.abort_all();
        while commands.join_next().await.is_some() {}
    });
    frontend
}
