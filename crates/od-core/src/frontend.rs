//! Bounded, runtime-independent messages at the desktop boundary.

use crate::protocol::{Command, CommandResult, Event};

pub struct FrontendRequest {
    pub id: u64,
    pub command: Command,
}

#[derive(Debug)]
pub enum FrontendEvent {
    Engine(Event),
    Reply { id: u64, result: CommandResult },
    Disconnected,
    Incompatible,
}

/// Only the GUI thread consumes events; the service never owns a GUI entity.
pub struct Frontend {
    pub requests: async_channel::Sender<FrontendRequest>,
    pub events: async_channel::Receiver<FrontendEvent>,
}

pub struct ServicePort {
    pub requests: async_channel::Receiver<FrontendRequest>,
    pub events: async_channel::Sender<FrontendEvent>,
}

pub fn channel() -> (Frontend, ServicePort) {
    let (commands, requests) = async_channel::bounded(128);
    let (events, observations) = async_channel::bounded(128);
    (
        Frontend {
            requests: commands,
            events: observations,
        },
        ServicePort { requests, events },
    )
}
