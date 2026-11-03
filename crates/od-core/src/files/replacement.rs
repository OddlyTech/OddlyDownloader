//! Preserve the original file until a separately downloaded replacement is verified.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::SystemTime;

use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};

use super::{parent, sibling, sync_directory};
use crate::checksum::{self, ChecksumError};

pub const PROOF_SUFFIX: &str = ".odreplace.json";
const MAX_PROOF_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginalFile {
    pub bytes: u64,
    pub modified: SystemTime,
    pub created: Option<SystemTime>,
    pub identity: Option<(u64, u64)>,
}

impl OriginalFile {
    pub fn read(path: &Path) -> io::Result<Self> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(changed());
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt as _;
            Some((metadata.dev(), metadata.ino()))
        };
        #[cfg(not(unix))]
        let identity = None;
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            identity,
        })
    }

    pub fn check(self, path: &Path) -> io::Result<()> {
        if Self::read(path)? != self {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replacement {
    pub original: OriginalFile,
    pub id: [u8; 16],
}

impl Replacement {
    pub fn new(original: OriginalFile) -> io::Result<Self> {
        let mut id = [0; 16];
        SystemRandom::new()
            .fill(&mut id)
            .map_err(|_| io::Error::other("cannot generate a replacement identifier"))?;
        Ok(Self { original, id })
    }
}

#[derive(Serialize, Deserialize)]
struct Proof {
    version: u8,
    replacement: Replacement,
    original_sha256: String,
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "the replacement target changed",
    )
}

fn read_proof(destination: &Path) -> io::Result<Option<Proof>> {
    let path = sibling(destination, PROOF_SUFFIX);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_PROOF_BYTES {
        return Err(changed());
    }
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_PROOF_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_PROOF_BYTES {
        return Err(changed());
    }
    let proof: Proof = serde_json::from_slice(&data).map_err(|_| changed())?;
    if proof.version != 1 {
        return Err(changed());
    }
    Ok(Some(proof))
}

/// The caller holds the destination lease; hashing belongs on a blocking worker.
pub fn prepare(
    destination: &Path,
    replacement: Replacement,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), ChecksumError> {
    if let Some(proof) = read_proof(destination)? {
        return verify_proof(destination, replacement, &proof, cancelled);
    }
    // Existing checkpoint data must retain the proof that originally authorized it.
    for suffix in [".odpart", ".odpart.json", super::RECEIPT_SUFFIX] {
        match std::fs::symlink_metadata(sibling(destination, suffix)) {
            Ok(_) => return Err(changed().into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    replacement.original.check(destination)?;
    let digest = checksum::inspect_with_cancel(destination, None, cancelled)?;
    replacement.original.check(destination)?;
    if digest.bytes != replacement.original.bytes {
        return Err(changed().into());
    }
    let proof = Proof {
        version: 1,
        replacement,
        original_sha256: digest.sha256,
    };
    let path = sibling(destination, PROOF_SUFFIX);
    let mut temporary = tempfile::Builder::new()
        .prefix(".od-replace-")
        .tempfile_in(parent(&path))?;
    temporary.write_all(&serde_json::to_vec(&proof).map_err(io::Error::other)?)?;
    temporary.as_file().sync_all()?;
    if cancelled() {
        return Err(ChecksumError::Cancelled);
    }
    temporary
        .persist_noclobber(&path)
        .map_err(|error| error.error)?;
    sync_directory(parent(&path))?;
    Ok(())
}

pub fn verify(
    destination: &Path,
    replacement: Replacement,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), ChecksumError> {
    let proof = read_proof(destination)?.ok_or_else(changed)?;
    verify_proof(destination, replacement, &proof, cancelled)
}

fn verify_proof(
    destination: &Path,
    replacement: Replacement,
    proof: &Proof,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), ChecksumError> {
    if proof.replacement != replacement {
        return Err(changed().into());
    }
    replacement.original.check(destination)?;
    let digest = checksum::inspect_with_cancel(destination, None, cancelled)?;
    replacement.original.check(destination)?;
    if digest.bytes != replacement.original.bytes || digest.sha256 != proof.original_sha256 {
        return Err(changed().into());
    }
    Ok(())
}

/// A late acknowledgement must not remove the proof of a newer replacement.
pub fn acknowledge(destination: &Path, id: [u8; 16]) -> io::Result<()> {
    if read_proof(destination)?.is_some_and(|proof| proof.replacement.id == id) {
        std::fs::remove_file(sibling(destination, PROOF_SUFFIX))?;
        sync_directory(parent(destination))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_rejects_changed_content_even_when_the_observed_timestamp_is_restored() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("original.bin");
        std::fs::write(&destination, b"original").unwrap();
        let replacement = Replacement::new(OriginalFile::read(&destination).unwrap()).unwrap();
        prepare(&destination, replacement, &|| false).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&destination)
            .unwrap();
        (&file).write_all(b"modified").unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(replacement.original.modified))
            .unwrap();
        assert_eq!(
            OriginalFile::read(&destination).unwrap(),
            replacement.original
        );
        assert!(verify(&destination, replacement, &|| false).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"modified");
    }

    #[test]
    fn missing_or_foreign_proofs_cannot_reauthorize_existing_partial_data() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("original.bin");
        std::fs::write(&destination, b"original").unwrap();
        let replacement = Replacement::new(OriginalFile::read(&destination).unwrap()).unwrap();
        prepare(&destination, replacement, &|| false).unwrap();
        let other = Replacement::new(replacement.original).unwrap();
        assert!(prepare(&destination, other, &|| false).is_err());
        acknowledge(&destination, other.id).unwrap();
        assert!(sibling(&destination, PROOF_SUFFIX).exists());
        std::fs::write(sibling(&destination, ".odpart"), b"partial").unwrap();
        acknowledge(&destination, replacement.id).unwrap();
        assert!(prepare(&destination, replacement, &|| false).is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"original");
    }
}
