//! Current-user local IPC and bounded little-endian length frames.

use std::io;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Listener, Stream};
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{Listener, Stream};

pub const MAX_COMMAND_BYTES: usize = 64 * 1024;
pub const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Endpoint {
    #[cfg(windows)]
    name: String,
    #[cfg(unix)]
    path: PathBuf,
    pub directory: PathBuf,
}

impl Endpoint {
    pub fn for_directory(path: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(path)?;
        let directory = path.canonicalize()?;
        #[cfg(windows)]
        {
            use sha2::{Digest as _, Sha256};
            let text = directory.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid data directory")
            })?;
            let digest = Sha256::digest(text.to_lowercase().as_bytes());
            let hash: String = digest[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            Ok(Self {
                name: format!(r"\\.\pipe\com.oddlydownloader.{hash}"),
                directory,
            })
        }
        #[cfg(unix)]
        {
            let path = directory.join("engine.sock");
            if path.as_os_str().as_encoded_bytes().len() >= 104 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "data directory is too long for a local socket",
                ));
            }
            Ok(Self { path, directory })
        }
    }

    pub async fn connect(&self) -> io::Result<Stream> {
        #[cfg(windows)]
        {
            windows::connect(self).await
        }
        #[cfg(unix)]
        {
            unix::connect(self).await
        }
    }
}

pub async fn read_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await?;
    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local message exceeds its size limit",
        ));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

pub async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    limit: usize,
) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > limit || bytes.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local message exceeds its size limit",
        ));
    }
    writer
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .await?;
    writer.write_all(bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn a_busy_pipe_waits_for_the_next_listener_instance() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_directory(directory.path()).unwrap();
        let mut listener = Listener::bind(&endpoint).await.unwrap();
        let mut first = endpoint.connect().await.unwrap();
        let second = endpoint.connect();
        tokio::pin!(second);
        // The only instance is occupied until accept creates its replacement.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut second)
                .await
                .is_err()
        );
        let mut first_peer = listener.accept().await.unwrap();
        let (second, second_peer) = tokio::join!(second, listener.accept());
        let mut second = second.unwrap();
        let mut second_peer = second_peer.unwrap();
        write_packet(&mut first, b"first", 64).await.unwrap();
        write_packet(&mut second, b"second", 64).await.unwrap();
        assert_eq!(read_packet(&mut first_peer, 64).await.unwrap(), b"first");
        assert_eq!(read_packet(&mut second_peer, 64).await.unwrap(), b"second");
    }

    #[tokio::test]
    async fn oversized_frames_are_rejected_before_waiting_for_payload() {
        let (mut sender, mut receiver) = tokio::io::duplex(16);
        sender
            .write_all(&((MAX_COMMAND_BYTES + 1) as u32).to_le_bytes())
            .await
            .unwrap();
        let error = read_packet(&mut receiver, MAX_COMMAND_BYTES)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn truncated_frames_fail_instead_of_becoming_messages() {
        let (mut sender, mut receiver) = tokio::io::duplex(16);
        sender.write_all(&10u32.to_le_bytes()).await.unwrap();
        sender.write_all(b"x").await.unwrap();
        drop(sender);
        assert_eq!(
            read_packet(&mut receiver, 10).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn local_endpoint_round_trips_and_rejects_a_second_listener() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_directory(directory.path()).unwrap();
        let mut listener = Listener::bind(&endpoint).await.unwrap();
        assert!(Listener::bind(&endpoint).await.is_err());
        let server = tokio::spawn(async move {
            loop {
                let mut peer = listener.accept().await.unwrap();
                let Ok(request) = read_packet(&mut peer, 64).await else {
                    continue;
                };
                assert_eq!(request, b"request");
                write_packet(&mut peer, b"response", 64).await.unwrap();
                let mut ack = [0];
                peer.read_exact(&mut ack).await.unwrap();
                break;
            }
        });
        let mut client = endpoint.connect().await.unwrap();
        write_packet(&mut client, b"request", 64).await.unwrap();
        assert_eq!(read_packet(&mut client, 64).await.unwrap(), b"response");
        client.write_all(&[0]).await.unwrap();
        server.await.unwrap();
    }
}
