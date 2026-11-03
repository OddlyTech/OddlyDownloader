//! Offline verification of release metadata and package bytes. Never downloads or installs.

use std::collections::BTreeSet;
use std::io::{self, Read};

use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

const MAX_ENVELOPE: usize = 96 * 1024;
const MAX_PAYLOAD: usize = 64 * 1024;
const MAX_PACKAGE: u64 = 1024 * 1024 * 1024;
const MAX_VALIDITY: u64 = 31 * 24 * 60 * 60;
const MANIFEST_DOMAIN: &[u8] = b"OddlyDownloader update manifest v1\0";
const PACKAGE_DOMAIN: &[u8] = b"OddlyDownloader update package v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseChannel {
    Stable,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageFormat {
    Nsis,
    Zip,
    Dmg,
    AppImage,
    Deb,
}

impl PackageFormat {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Nsis => "nsis",
            Self::Zip => "zip",
            Self::Dmg => "dmg",
            Self::AppImage => "appimage",
            Self::Deb => "deb",
        }
    }

    fn supports(self, target: &str) -> bool {
        matches!(
            (target, self),
            ("x86_64-pc-windows-msvc", Self::Nsis | Self::Zip)
                | ("x86_64-apple-darwin" | "aarch64-apple-darwin", Self::Dmg)
                | ("x86_64-unknown-linux-gnu", Self::AppImage | Self::Deb)
        )
    }
}

/// Untrusted wire types are distinct from the verified types below.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestEnvelope {
    pub format_version: u32,
    pub key_id: String,
    pub payload: String,
    pub signature: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDocument {
    pub product: String,
    pub channel: ReleaseChannel,
    pub version: String,
    pub published_at: u64,
    pub expires_at: u64,
    pub notes: String,
    pub packages: Vec<PackageDocument>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDocument {
    pub target: String,
    pub format: PackageFormat,
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
    pub signature: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    #[error("invalid update trust configuration")]
    Trust,
    #[error("invalid update envelope")]
    Envelope,
    #[error("update manifest signature verification failed")]
    ManifestSignature,
    #[error("invalid update metadata")]
    Metadata,
    #[error("update manifest is expired or has invalid timestamps")]
    Time,
    #[error("update channel does not match")]
    Channel,
    #[error("update version is invalid or is not newer")]
    Version,
    #[error("update target or package format is unsupported")]
    Target,
    #[error("update package signature verification failed")]
    PackageSignature,
    #[error("update package size does not match")]
    PackageSize,
    #[error("update package checksum does not match")]
    PackageChecksum,
    #[error("update package could not be read")]
    Read,
}

pub struct TrustedKey {
    id: String,
    public_key: [u8; 32],
}

impl TrustedKey {
    pub fn new(id: String, public_key: [u8; 32]) -> Result<Self, UpdateError> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(UpdateError::Trust);
        }
        Ok(Self { id, public_key })
    }
}

pub struct ManifestVerifier {
    keys: Vec<TrustedKey>,
}

pub struct UpdateContext<'a> {
    pub current_version: &'a str,
    pub channel: ReleaseChannel,
    pub target: &'a str,
    pub now: u64,
}

pub enum ReleaseCheck {
    Current,
    Available(VerifiedUpdate),
}

/// Fields are private and this type deliberately cannot be deserialized.
pub struct VerifiedUpdate {
    version: String,
    notes: String,
    expires_at: u64,
    packages: Vec<VerifiedPackage>,
}

impl VerifiedUpdate {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn notes(&self) -> &str {
        &self.notes
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    pub fn packages(&self) -> &[VerifiedPackage] {
        &self.packages
    }
}

/// A trusted package description is not permission to execute the package.
pub struct VerifiedPackage {
    target: String,
    format: PackageFormat,
    url: Url,
    bytes: u64,
    digest: [u8; 32],
    signature: [u8; 64],
    public_key: [u8; 32],
    signed: Vec<u8>,
    expires_at: u64,
}

impl VerifiedPackage {
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn format(&self) -> PackageFormat {
        self.format
    }

    /// May contain a query token; callers must not log the raw URL.
    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn sha256(&self) -> &[u8; 32] {
        &self.digest
    }

    pub fn verify_package(&self, mut source: impl Read, now: u64) -> Result<(), UpdateError> {
        if now >= self.expires_at {
            return Err(UpdateError::Time);
        }
        let mut count = 0_u64;
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(UpdateError::Read),
            };
            count += read as u64;
            if count > self.bytes {
                return Err(UpdateError::PackageSize);
            }
            digest.update(&buffer[..read]);
        }
        if count != self.bytes {
            return Err(UpdateError::PackageSize);
        }
        let actual: [u8; 32] = digest.finalize().into();
        if actual != self.digest {
            return Err(UpdateError::PackageChecksum);
        }
        UnparsedPublicKey::new(&ED25519, self.public_key)
            .verify(&self.signed, &self.signature)
            .map_err(|_| UpdateError::PackageSignature)
    }
}

impl ManifestVerifier {
    pub fn new(keys: Vec<TrustedKey>) -> Result<Self, UpdateError> {
        let unique: BTreeSet<_> = keys.iter().map(|key| &key.id).collect();
        if keys.is_empty() || keys.len() > 16 || unique.len() != keys.len() {
            return Err(UpdateError::Trust);
        }
        Ok(Self { keys })
    }

    pub fn verify(
        &self,
        envelope: &[u8],
        context: UpdateContext<'_>,
    ) -> Result<VerifiedUpdate, UpdateError> {
        match self.check(envelope, context)? {
            ReleaseCheck::Available(update) => Ok(update),
            ReleaseCheck::Current => Err(UpdateError::Version),
        }
    }

    /// Even a current-version response must pass every trust and package check.
    pub fn check(
        &self,
        envelope: &[u8],
        context: UpdateContext<'_>,
    ) -> Result<ReleaseCheck, UpdateError> {
        if envelope.len() > MAX_ENVELOPE {
            return Err(UpdateError::Envelope);
        }
        let envelope: ManifestEnvelope =
            serde_json::from_slice(envelope).map_err(|_| UpdateError::Envelope)?;
        if envelope.format_version != 1 {
            return Err(UpdateError::Envelope);
        }
        let key = self
            .keys
            .iter()
            .find(|key| key.id == envelope.key_id)
            .ok_or(UpdateError::Trust)?;
        let signature = decode_hex::<64>(&envelope.signature).ok_or(UpdateError::Envelope)?;
        let signed = manifest_signature_input(&envelope.payload)?;
        UnparsedPublicKey::new(&ED25519, key.public_key)
            .verify(&signed, &signature)
            .map_err(|_| UpdateError::ManifestSignature)?;
        let document: ManifestDocument =
            serde_json::from_str(&envelope.payload).map_err(|_| UpdateError::Metadata)?;
        if document.product != "OddlyDownloader"
            || document.packages.is_empty()
            || document.packages.len() > 8
            || document.notes.len() > 4096
            || document
                .notes
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(UpdateError::Metadata);
        }
        if document.channel != context.channel {
            return Err(UpdateError::Channel);
        }
        let version = parse_version(&document.version)?;
        let current = parse_version(context.current_version)?;
        if context.channel == ReleaseChannel::Stable && !version.pre.is_empty() {
            return Err(UpdateError::Version);
        }
        if document.published_at > context.now.saturating_add(300)
            || document.expires_at <= context.now
            || !document
                .expires_at
                .checked_sub(document.published_at)
                .is_some_and(|duration| duration > 0 && duration <= MAX_VALIDITY)
        {
            return Err(UpdateError::Time);
        }
        let mut unique = BTreeSet::new();
        let mut packages = Vec::new();
        for package in document.packages {
            if !unique.insert((package.target.clone(), package.format)) {
                return Err(UpdateError::Metadata);
            }
            let digest = decode_hex::<32>(&package.sha256).ok_or(UpdateError::Metadata)?;
            let signature = decode_hex::<64>(&package.signature).ok_or(UpdateError::Metadata)?;
            let signed = package_signature_input(
                &document.version,
                &package.target,
                package.format,
                package.bytes,
                &digest,
            )?;
            if package.url.len() > 4096 {
                return Err(UpdateError::Metadata);
            }
            let url = Url::parse(&package.url).map_err(|_| UpdateError::Metadata)?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(UpdateError::Metadata);
            }
            UnparsedPublicKey::new(&ED25519, key.public_key)
                .verify(&signed, &signature)
                .map_err(|_| UpdateError::PackageSignature)?;
            if package.target == context.target {
                packages.push(VerifiedPackage {
                    target: package.target,
                    format: package.format,
                    url,
                    bytes: package.bytes,
                    digest,
                    signature,
                    public_key: key.public_key,
                    signed,
                    expires_at: document.expires_at,
                });
            }
        }
        if packages.is_empty() {
            return Err(UpdateError::Target);
        }
        match version.cmp_precedence(&current) {
            std::cmp::Ordering::Less => Err(UpdateError::Version),
            std::cmp::Ordering::Equal => Ok(ReleaseCheck::Current),
            std::cmp::Ordering::Greater => Ok(ReleaseCheck::Available(VerifiedUpdate {
                version: document.version,
                notes: document.notes,
                expires_at: document.expires_at,
                packages,
            })),
        }
    }
}

/// Release tooling signs these exact bytes, then hex-encodes the 64-byte signature.
pub fn manifest_signature_input(payload: &str) -> Result<Vec<u8>, UpdateError> {
    if payload.is_empty() || payload.len() > MAX_PAYLOAD {
        return Err(UpdateError::Envelope);
    }
    let mut signed = MANIFEST_DOMAIN.to_vec();
    signed.extend_from_slice(payload.as_bytes());
    Ok(signed)
}

/// Canonical descriptor: domain, NUL-terminated version/target/format, u64 BE size, SHA-256.
pub fn package_signature_input(
    release: &str,
    target: &str,
    format: PackageFormat,
    bytes: u64,
    digest: &[u8; 32],
) -> Result<Vec<u8>, UpdateError> {
    parse_version(release)?;
    if !format.supports(target) {
        return Err(UpdateError::Target);
    }
    if bytes == 0 || bytes > MAX_PACKAGE {
        return Err(UpdateError::PackageSize);
    }
    let mut signed = PACKAGE_DOMAIN.to_vec();
    for part in [release, target, format.tag()] {
        signed.extend_from_slice(part.as_bytes());
        signed.push(0);
    }
    signed.extend_from_slice(&bytes.to_be_bytes());
    signed.extend_from_slice(digest);
    Ok(signed)
}

fn parse_version(value: &str) -> Result<Version, UpdateError> {
    if value.len() > 128 {
        return Err(UpdateError::Version);
    }
    Version::parse(value).map_err(|_| UpdateError::Version)
}

fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != N * 2 {
        return None;
    }
    let digit = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut decoded = [0; N];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        decoded[index] = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(decoded)
}

#[cfg(test)]
mod tests;
