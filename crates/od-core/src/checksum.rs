//! Streaming file verification shared by downloads and publication recovery.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
}

impl HashAlgorithm {
    const fn hex_length(self) -> usize {
        match self {
            Self::Md5 => 32,
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checksum {
    pub algorithm: HashAlgorithm,
    pub value: String,
}

impl Checksum {
    pub fn validate(&self) -> Result<(), ChecksumError> {
        if self.value.len() != self.algorithm.hex_length()
            || !self.value.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ChecksumError::Invalid);
        }
        Ok(())
    }
}

impl FromStr for Checksum {
    type Err = ChecksumError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (algorithm, value) = text.split_once(':').ok_or(ChecksumError::Invalid)?;
        let algorithm = match algorithm {
            "md5" => HashAlgorithm::Md5,
            "sha1" => HashAlgorithm::Sha1,
            "sha256" => HashAlgorithm::Sha256,
            _ => return Err(ChecksumError::Invalid),
        };
        let checksum = Self {
            algorithm,
            value: value.to_ascii_lowercase(),
        };
        checksum.validate()?;
        Ok(checksum)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ChecksumError {
    #[error(
        "checksum must be md5, sha1 or sha256 followed by a colon and the full hexadecimal digest"
    )]
    Invalid,
    #[error("downloaded file does not match the expected checksum")]
    Mismatch,
    #[error("checksum verification cancelled")]
    Cancelled,
    #[error("reading the file for checksum verification failed")]
    Io(#[from] io::Error),
}

pub struct FileDigest {
    pub bytes: u64,
    pub sha256: String,
}

pub(crate) fn hex(bytes: impl IntoIterator<Item = u8>) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::new();
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 15) as usize] as char);
    }
    text
}

/// Compute the recovery digest and any requested legacy checksum in one read.
/// MD5 and SHA-1 compare user-provided file checksums, never update signatures.
pub fn inspect(path: &Path, expected: Option<&Checksum>) -> Result<FileDigest, ChecksumError> {
    inspect_with_cancel(path, expected, &|| false)
}

pub fn inspect_with_cancel(
    path: &Path,
    expected: Option<&Checksum>,
    cancelled: &dyn Fn() -> bool,
) -> Result<FileDigest, ChecksumError> {
    if let Some(expected) = expected {
        expected.validate()?;
    }
    if cancelled() {
        return Err(ChecksumError::Cancelled);
    }
    let mut file = File::open(path)?;
    let mut sha256 = Sha256::new();
    let mut md5 = expected
        .filter(|sum| sum.algorithm == HashAlgorithm::Md5)
        .map(|_| md5::Md5::new());
    let mut sha1 = expected
        .filter(|sum| sum.algorithm == HashAlgorithm::Sha1)
        .map(|_| sha1_smol::Sha1::new());
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        if cancelled() {
            return Err(ChecksumError::Cancelled);
        }
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        sha256.update(chunk);
        if let Some(md5) = &mut md5 {
            md5.update(chunk);
        }
        if let Some(sha1) = &mut sha1 {
            sha1.update(chunk);
        }
        bytes = bytes
            .checked_add(count as u64)
            .ok_or_else(|| io::Error::other("file length overflow"))?;
    }
    let sha256 = hex(sha256.finalize());
    if let Some(expected) = expected {
        let actual = match expected.algorithm {
            HashAlgorithm::Md5 => hex(md5.expect("selected digest").finalize()),
            HashAlgorithm::Sha1 => hex(sha1.expect("selected digest").digest().bytes()),
            HashAlgorithm::Sha256 => sha256.clone(),
        };
        if !actual.eq_ignore_ascii_case(&expected.value) {
            return Err(ChecksumError::Mismatch);
        }
    }
    Ok(FileDigest { bytes, sha256 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_hash_vectors_cover_empty_short_and_large_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture");
        for (data, sums) in [
            (
                Vec::new(),
                [
                    "md5:d41d8cd98f00b204e9800998ecf8427e",
                    "sha1:da39a3ee5e6b4b0d3255bfef95601890afd80709",
                    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                ],
            ),
            (
                b"abc".to_vec(),
                [
                    "md5:900150983cd24fb0d6963f7d28e17f72",
                    "sha1:a9993e364706816aba3e25717850c26c9cd0d89d",
                    "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                ],
            ),
            (
                vec![b'a'; 1_000_000],
                [
                    "md5:7707d6ae4e027c70eea2a935c2296f21",
                    "sha1:34aa973cd4c4daa4f61eeb2bdbad27316534016f",
                    "sha256:cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
                ],
            ),
            // Independently generated with Python hashlib; crosses the read buffer.
            (
                vec![b'a'; 3 * 1024 * 1024 + 17],
                [
                    "md5:3112e9147448d72d800213e0a209052d",
                    "sha1:32b5205674c0ea5b3a17e18c5d64ee26df0681c4",
                    "sha256:8cb91458835f2fefeb12cf01e67a7ea18523a0567d4835a974dc04c2ddbb955b",
                ],
            ),
        ] {
            std::fs::write(&path, &data).unwrap();
            for checksum in sums {
                let mut expected: Checksum = checksum.parse().unwrap();
                expected.value.make_ascii_uppercase();
                let result = inspect(&path, Some(&expected)).unwrap();
                assert_eq!(result.bytes, data.len() as u64);
                assert_eq!(result.sha256, sums[2].strip_prefix("sha256:").unwrap());
            }
        }
    }

    #[test]
    fn invalid_checksums_and_mismatches_do_not_modify_the_file() {
        for text in [
            "sha256",
            "sha256:00",
            "md5:",
            "SHA256:00",
            "sha1:secret",
            "bad:00",
        ] {
            let error = text.parse::<Checksum>().unwrap_err();
            assert!(!format!("{error:?} {error}").contains("secret"));
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture");
        std::fs::write(&path, b"unchanged").unwrap();
        let expected: Checksum = "md5:d41d8cd98f00b204e9800998ecf8427e".parse().unwrap();
        assert!(matches!(
            inspect(&path, Some(&expected)),
            Err(ChecksumError::Mismatch)
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"unchanged");
    }

    #[test]
    fn cancellation_is_observed_between_bounded_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large");
        let file = File::create(&path).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();
        let checks = std::cell::Cell::new(0);
        let result = inspect_with_cancel(&path, None, &|| {
            checks.set(checks.get() + 1);
            checks.get() == 3
        });
        assert!(matches!(result, Err(ChecksumError::Cancelled)));
        assert_eq!(file.metadata().unwrap().len(), 16 * 1024 * 1024);
    }
}
