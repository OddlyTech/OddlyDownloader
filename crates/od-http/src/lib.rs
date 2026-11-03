//! Multi-connection HTTP downloads with IDM-style dynamic segmentation.

pub mod adaptive;
mod auth;
pub mod budget;
pub mod download;
mod error;
pub mod ftp;
pub mod probe;
pub mod proxy;
mod publication;
mod runtime_control;
pub mod segments;
mod storage;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;
mod transport;
mod validator;

pub use download::{
    CheckpointMetrics, DownloadOptions, Downloader, Outcome, Progress, client, client_builder,
    download,
};
pub use error::TransferError;
pub use runtime_control::ConnectionFeedback;

#[cfg(test)]
mod tests;
