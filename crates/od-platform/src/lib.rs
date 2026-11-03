//! Platform services with no implicit registration or system-setting changes.

pub mod disk;
pub mod ipc;
#[cfg(feature = "keychain")]
pub mod keychain;
pub mod origin;
pub mod process;
pub mod proxy;
pub mod startup;
