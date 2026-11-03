use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::PathBuf;

use tokio::net::{UnixListener, UnixStream};

use super::Endpoint;

pub type Stream = UnixStream;

pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

impl Listener {
    /// The caller must hold the engine's data-directory owner lock.
    pub async fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        match std::fs::symlink_metadata(&endpoint.path) {
            Ok(metadata) => {
                // SAFETY: geteuid takes no arguments and has no side effects.
                let current_user = unsafe { libc::geteuid() };
                if !metadata.file_type().is_socket() || metadata.uid() != current_user {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "existing endpoint is not an owned socket",
                    ));
                }
                match UnixStream::connect(&endpoint.path).await {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            "engine endpoint is already active",
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&endpoint.path)?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&endpoint.path)?;
        std::fs::set_permissions(&endpoint.path, std::fs::Permissions::from_mode(0o600))?;
        let metadata = std::fs::symlink_metadata(&endpoint.path)?;
        Ok(Self {
            listener,
            path: endpoint.path.clone(),
            identity: (metadata.dev(), metadata.ino()),
        })
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && (metadata.dev(), metadata.ino()) == self.identity
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub async fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    UnixStream::connect(&endpoint.path).await
}
