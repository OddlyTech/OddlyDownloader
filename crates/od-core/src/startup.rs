//! Local desktop integration messages, deliberately separate from public engine IPC.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupState {
    Disabled,
    Enabled,
    Occupied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupError {
    Unavailable,
    Conflict,
    Storage,
}

#[derive(Debug)]
pub enum StartupCommand {
    Read,
    Set {
        expected: StartupState,
        enabled: bool,
    },
}

#[derive(Debug)]
pub struct StartupRequest {
    pub id: u64,
    pub command: StartupCommand,
}

#[derive(Debug)]
pub struct StartupReply {
    pub id: u64,
    pub result: Result<StartupState, StartupError>,
}

pub struct StartupFrontend {
    pub requests: async_channel::Sender<StartupRequest>,
    pub replies: async_channel::Receiver<StartupReply>,
}

pub struct StartupPort {
    pub requests: async_channel::Receiver<StartupRequest>,
    pub replies: async_channel::Sender<StartupReply>,
}

pub fn channel() -> (StartupFrontend, StartupPort) {
    let (requests, incoming) = async_channel::bounded(4);
    let (outgoing, replies) = async_channel::bounded(4);
    (
        StartupFrontend { requests, replies },
        StartupPort {
            requests: incoming,
            replies: outgoing,
        },
    )
}
