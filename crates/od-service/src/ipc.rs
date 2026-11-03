//! Versioned request/reply and bounded event streams over current-user IPC.

use std::io;
use std::time::Duration;

use anyhow::{Context as _, bail};
use od_core::PROTOCOL_VERSION;
use od_core::engine::EngineHandle;
use od_core::protocol::{
    Command, CommandEnvelope, CommandError, Event, EventEnvelope, ReplyEnvelope, Response,
};
use od_platform::ipc::{self, Endpoint, Listener, Stream};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinSet;

pub fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

pub async fn serve(mut listener: Listener, handle: EngineHandle) -> anyhow::Result<()> {
    let mut peers = JoinSet::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let mut signal_enabled = true;
    let result = loop {
        tokio::select! {
            incoming = listener.accept(), if peers.len() < 64 => {
                match incoming {
                    Ok(stream) => {
                        let handle = handle.clone();
                        peers.spawn(async move { let _ = serve_peer(stream, handle).await; });
                    }
                    Err(error) => break Err(error.into()),
                }
            }
            _ = peers.join_next(), if !peers.is_empty() => {}
            signal = &mut signal, if signal_enabled => {
                signal_enabled = false;
                if signal.is_ok() {
                    let _ = handle.execute(Command::Shutdown).await;
                    break Ok(());
                }
            }
            _ = ticker.tick() => {
                if handle.is_closed() { break Ok(()); }
            }
        }
    };
    drop(listener);
    if !handle.is_closed() {
        let _ = handle.execute(Command::Shutdown).await;
    }
    if tokio::time::timeout(Duration::from_secs(5), async {
        while peers.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        peers.abort_all();
        while peers.join_next().await.is_some() {}
    }
    result
}

async fn serve_peer(mut stream: Stream, handle: EngineHandle) -> io::Result<()> {
    let payload = tokio::time::timeout(
        Duration::from_secs(5),
        ipc::read_packet(&mut stream, ipc::MAX_COMMAND_BYTES),
    )
    .await
    .map_err(|_| timed_out())??;
    let mut events = None;
    let result = match serde_json::from_slice::<CommandEnvelope>(&payload) {
        Ok(request) if request.v != PROTOCOL_VERSION => Err(CommandError::Version),
        Ok(CommandEnvelope {
            command: command @ (Command::Subscribe | Command::SubscribeInteractive),
            ..
        }) => match if matches!(command, Command::SubscribeInteractive) {
            handle.subscribe_interactive().await
        } else {
            handle.subscribe().await
        } {
            Ok(receiver) => {
                events = Some(receiver);
                Ok(Response::Subscribed)
            }
            Err(error) => Err(error),
        },
        Ok(request) => {
            tokio::time::timeout(Duration::from_secs(60), handle.execute(request.command))
                .await
                .unwrap_or(Err(CommandError::Unavailable))
        }
        Err(_) => Err(CommandError::InvalidRequest),
    };
    let reply = ReplyEnvelope {
        v: PROTOCOL_VERSION,
        result,
    };
    let bytes = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    tokio::time::timeout(
        Duration::from_secs(5),
        ipc::write_packet(&mut stream, &bytes, ipc::MAX_REPLY_BYTES),
    )
    .await
    .map_err(|_| timed_out())??;
    // Keep the server handle alive until the Windows client consumes the reply.
    let acknowledgement = tokio::time::timeout(Duration::from_secs(5), stream.read_u8()).await;
    if let Some(events) = events {
        if !matches!(acknowledgement, Ok(Ok(0))) {
            return Ok(());
        }
        loop {
            let event = tokio::select! {
                event = events.recv() => match event { Ok(event) => event, Err(_) => break },
                _ = stream.read_u8() => break,
            };
            let stopped = matches!(event, Event::EngineStopped { .. });
            let bytes = serde_json::to_vec(&EventEnvelope {
                v: PROTOCOL_VERSION,
                event,
            })
            .map_err(io::Error::other)?;
            tokio::time::timeout(
                Duration::from_secs(5),
                ipc::write_packet(&mut stream, &bytes, ipc::MAX_REPLY_BYTES),
            )
            .await
            .map_err(|_| timed_out())??;
            if stopped {
                break;
            }
        }
    }
    Ok(())
}

pub async fn exchange(mut stream: Stream, command: Command) -> anyhow::Result<Response> {
    exchange_on(&mut stream, command).await
}

async fn exchange_on(stream: &mut Stream, command: Command) -> anyhow::Result<Response> {
    let bytes = serde_json::to_vec(&CommandEnvelope {
        v: PROTOCOL_VERSION,
        command,
    })?;
    if bytes.len() > ipc::MAX_COMMAND_BYTES {
        bail!("local command is too large");
    }
    let reply = tokio::time::timeout(Duration::from_secs(60), async {
        ipc::write_packet(stream, &bytes, ipc::MAX_COMMAND_BYTES).await?;
        let bytes = ipc::read_packet(stream, ipc::MAX_REPLY_BYTES).await?;
        let reply: ReplyEnvelope = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid engine response"))?;
        stream.write_all(&[0]).await?;
        Ok::<_, io::Error>(reply)
    })
    .await
    .context("engine request timed out; its outcome may be unknown")??;
    if reply.v != PROTOCOL_VERSION {
        return Err(CommandError::Version.into());
    }
    reply.result.map_err(Into::into)
}

pub async fn subscribe(endpoint: &Endpoint) -> anyhow::Result<async_channel::Receiver<Event>> {
    subscribe_kind(endpoint, false).await
}

pub async fn subscribe_interactive(
    endpoint: &Endpoint,
) -> anyhow::Result<async_channel::Receiver<Event>> {
    subscribe_kind(endpoint, true).await
}

async fn subscribe_kind(
    endpoint: &Endpoint,
    interactive: bool,
) -> anyhow::Result<async_channel::Receiver<Event>> {
    let mut stream = endpoint.connect().await?;
    let command = if interactive {
        Command::SubscribeInteractive
    } else {
        Command::Subscribe
    };
    if !matches!(
        exchange_on(&mut stream, command).await?,
        Response::Subscribed
    ) {
        bail!("engine did not accept the event subscription");
    }
    let (sender, receiver) = async_channel::bounded(64);
    tokio::spawn(async move {
        loop {
            let bytes = tokio::select! {
                _ = sender.closed() => break,
                result = ipc::read_packet(&mut stream, ipc::MAX_REPLY_BYTES) => match result { Ok(bytes) => bytes, Err(_) => break },
            };
            let Ok(EventEnvelope { v, event }) = serde_json::from_slice::<EventEnvelope>(&bytes)
            else {
                break;
            };
            if v != PROTOCOL_VERSION {
                break;
            }
            let stopped = matches!(event, Event::EngineStopped { .. });
            if sender.send(event).await.is_err() || stopped {
                break;
            }
        }
    });
    Ok(receiver)
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "local connection timed out")
}
