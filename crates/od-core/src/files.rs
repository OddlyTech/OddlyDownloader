//! Cross-process destination leases and durable proof of completed publication.

pub mod replacement;

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::checksum::{self, Checksum, ChecksumError, FileDigest};

pub const LOCK_SUFFIX: &str = ".odpart.lock";
pub const RECEIPT_SUFFIX: &str = ".odcomplete.json";
const MAX_RECEIPT_BYTES: u64 = 4096;

pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Includes dangling links; a stable lock file alone does not reserve data.
pub fn destination_occupied(path: &Path) -> io::Result<bool> {
    for suffix in [
        "",
        ".odpart",
        ".odpart.json",
        RECEIPT_SUFFIX,
        replacement::PROOF_SUFFIX,
    ] {
        match std::fs::symlink_metadata(sibling(path, suffix)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Keep the stable lock file: unlinking it could allow a second independent lease.
pub struct DestinationLease {
    _file: File,
}

impl DestinationLease {
    pub fn acquire(destination: &Path) -> io::Result<Self> {
        let name = destination.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "destination has no filename")
        })?;
        let destination = parent(destination).canonicalize()?.join(name);
        let lock_path = sibling(&destination, LOCK_SUFFIX);
        if let Ok(metadata) = std::fs::symlink_metadata(&lock_path)
            && !metadata.file_type().is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination lock is not a regular file",
            ));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(lock_path)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "another transfer owns the destination",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        Ok(Self { _file: file })
    }
}

#[derive(Serialize, Deserialize)]
struct CompletionReceipt {
    version: u8,
    source_digest: String,
    bytes: u64,
    sha256: String,
    #[serde(default)]
    replacement_id: Option<[u8; 16]>,
}

fn hex(bytes: impl IntoIterator<Item = u8>) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::new();
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 15) as usize] as char);
    }
    text
}

fn source_digest(source: &str) -> String {
    hex(Sha256::digest(source.as_bytes()))
}

fn file_digest(path: &Path) -> io::Result<(u64, String)> {
    let digest = checksum::inspect(path, None).map_err(checksum_io_error)?;
    Ok((digest.bytes, digest.sha256))
}

fn checksum_io_error(error: ChecksumError) -> io::Error {
    match error {
        ChecksumError::Io(error) => error,
        ChecksumError::Cancelled => io::Error::new(io::ErrorKind::Interrupted, error),
        _ => io::Error::new(io::ErrorKind::InvalidData, error),
    }
}

/// Called after data sync and before the no-clobber rename, while holding a lease.
pub fn prepare_completion(part: &Path, destination: &Path, source: &str) -> io::Result<()> {
    let (bytes, sha256) = file_digest(part)?;
    prepare_verified_completion(destination, source, &FileDigest { bytes, sha256 })
}

/// The digest must describe the synced partial file protected by the caller's lease.
pub fn prepare_verified_completion(
    destination: &Path,
    source: &str,
    digest: &FileDigest,
) -> io::Result<()> {
    prepare_verified_replacement(destination, source, digest, None)
}

pub fn prepare_verified_replacement(
    destination: &Path,
    source: &str,
    digest: &FileDigest,
    replacement_id: Option<[u8; 16]>,
) -> io::Result<()> {
    let receipt = CompletionReceipt {
        version: 1,
        source_digest: source_digest(source),
        bytes: digest.bytes,
        sha256: digest.sha256.clone(),
        replacement_id,
    };
    let path = sibling(destination, RECEIPT_SUFFIX);
    let mut temporary = tempfile::Builder::new()
        .prefix(".od-completion-")
        .tempfile_in(parent(&path))?;
    temporary.write_all(&serde_json::to_vec(&receipt).map_err(io::Error::other)?)?;
    temporary.as_file().sync_all()?;
    temporary.persist(&path).map_err(|error| error.error)?;
    sync_directory(parent(&path))
}

fn read_receipt(destination: &Path) -> io::Result<Option<CompletionReceipt>> {
    let path = sibling(destination, RECEIPT_SUFFIX);
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > MAX_RECEIPT_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

/// A matching length alone never proves that the destination belongs to this task.
pub fn recover_completion(destination: &Path, source: &str) -> io::Result<Option<u64>> {
    recover_verified_completion(destination, source, None, &|| false).map_err(checksum_io_error)
}

pub fn recover_verified_completion(
    destination: &Path,
    source: &str,
    expected: Option<&Checksum>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<u64>, ChecksumError> {
    recover_verified_replacement(destination, source, expected, None, cancelled)
}

pub fn recover_verified_replacement(
    destination: &Path,
    source: &str,
    expected: Option<&Checksum>,
    replacement_id: Option<[u8; 16]>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<u64>, ChecksumError> {
    let Some(receipt) = read_receipt(destination)? else {
        return Ok(None);
    };
    if receipt.version != 1
        || receipt.source_digest != source_digest(source)
        || receipt.replacement_id != replacement_id
    {
        return Ok(None);
    }
    // Identical old and new bytes do not prove the rename happened. The source
    // path disappears only when the verified replacement has been published.
    if replacement_id.is_some() {
        match std::fs::symlink_metadata(sibling(destination, ".odpart")) {
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let metadata = match std::fs::symlink_metadata(destination) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() || metadata.len() != receipt.bytes {
        return Ok(None);
    }
    let digest = checksum::inspect_with_cancel(destination, expected, cancelled)?;
    Ok((digest.bytes == receipt.bytes && digest.sha256 == receipt.sha256).then_some(digest.bytes))
}

/// Best-effort cleanup only after the completed database state is durable.
pub fn acknowledge_completion(destination: &Path, source: &str) -> io::Result<()> {
    if !sibling(destination, RECEIPT_SUFFIX).try_exists()? {
        return Ok(());
    }
    let _lease = DestinationLease::acquire(destination)?;
    if let Some(receipt) = read_receipt(destination)?
        && receipt.version == 1
        && receipt.source_digest == source_digest(source)
    {
        if let Some(id) = receipt.replacement_id {
            replacement::acknowledge(destination, id)?;
        }
        std::fs::remove_file(sibling(destination, RECEIPT_SUFFIX))?;
        sync_directory(parent(destination))?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_lease_is_exclusive_and_recovers_when_released() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("file.bin");
        let lease = DestinationLease::acquire(&destination).unwrap();
        assert!(
            matches!(DestinationLease::acquire(&destination), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        drop(lease);
        assert!(DestinationLease::acquire(&destination).is_ok());
        assert!(sibling(&destination, LOCK_SUFFIX).exists());
    }

    #[test]
    fn completion_proof_survives_publication_but_rejects_changed_content_or_source() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("file.bin");
        let part = sibling(&destination, ".odpart");
        let source = "https://example.test/file?token=private";
        std::fs::write(&part, b"verified content").unwrap();
        prepare_completion(&part, &destination, source).unwrap();
        assert_eq!(recover_completion(&destination, source).unwrap(), None);
        std::fs::rename(&part, &destination).unwrap();
        assert_eq!(recover_completion(&destination, source).unwrap(), Some(16));
        assert_eq!(
            recover_completion(&destination, "https://example.test/different").unwrap(),
            None
        );
        assert!(
            !std::fs::read_to_string(sibling(&destination, RECEIPT_SUFFIX))
                .unwrap()
                .contains("private")
        );
        std::fs::write(&destination, b"modified content").unwrap();
        assert_eq!(recover_completion(&destination, source).unwrap(), None);
        acknowledge_completion(&destination, source).unwrap();
        assert!(!sibling(&destination, RECEIPT_SUFFIX).exists());
        assert_eq!(std::fs::read(destination).unwrap(), b"modified content");
    }

    #[test]
    fn unrelated_files_and_corrupt_receipts_cannot_be_adopted() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("existing.bin");
        std::fs::write(&destination, b"existing").unwrap();
        assert_eq!(
            recover_completion(&destination, "https://example.test/").unwrap(),
            None
        );
        std::fs::write(
            sibling(&destination, RECEIPT_SUFFIX),
            vec![0; MAX_RECEIPT_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(
            recover_completion(&destination, "https://example.test/").unwrap(),
            None
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"existing");
    }
}
