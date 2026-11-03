//! Application models, persistence and the command/event boundary.

pub mod checksum;
pub mod cli;
pub mod creation;
pub mod engine;
pub mod files;
pub mod frontend;
pub mod hosts;
pub mod model;
pub mod naming;
pub mod preview;
pub mod privacy;
pub mod protocol;
pub mod proxy;
pub mod secrets;
pub mod settings;
pub mod startup;
pub mod store;
pub mod update;

pub use privacy::{RedactedUrl, redact_source};

/// Version negotiated by application and native-messaging clients.
pub const PROTOCOL_VERSION: u16 = 1;
