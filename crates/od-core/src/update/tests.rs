use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

const NOW: u64 = 2_000_000;
const TARGET: &str = "x86_64-pc-windows-msvc";
const CONTENT: &[u8] = b"offline installer fixture, never executed";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct Fixture {
    pair: Ed25519KeyPair,
    verifier: ManifestVerifier,
}

impl Fixture {
    fn new() -> Self {
        // This deterministic seed belongs only to the test fixture, never a release configuration.
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let key = pair.public_key().as_ref().try_into().unwrap();
        let verifier =
            ManifestVerifier::new(vec![TrustedKey::new("fixture".into(), key).unwrap()]).unwrap();
        Self { pair, verifier }
    }

    fn document(&self) -> ManifestDocument {
        let mut document = ManifestDocument {
            product: "OddlyDownloader".into(),
            channel: ReleaseChannel::Stable,
            version: "0.2.0".into(),
            published_at: NOW - 60,
            expires_at: NOW + 3600,
            notes: "修复下载与更新校验。\nOffline fixture only.".into(),
            packages: vec![PackageDocument {
                target: TARGET.into(),
                format: PackageFormat::Nsis,
                url: "https://updates.example.test/installer.exe?token=synthetic-secret".into(),
                bytes: CONTENT.len() as u64,
                sha256: hex(&Sha256::digest(CONTENT)),
                signature: String::new(),
            }],
        };
        self.sign_packages(&mut document);
        document
    }

    fn sign_packages(&self, document: &mut ManifestDocument) {
        for package in &mut document.packages {
            let message = package_signature_input(
                &document.version,
                &package.target,
                package.format,
                package.bytes,
                &decode_hex(&package.sha256).unwrap(),
            )
            .unwrap();
            package.signature = hex(self.pair.sign(&message).as_ref());
        }
    }

    fn envelope(&self, document: &ManifestDocument) -> Vec<u8> {
        self.envelope_payload(serde_json::to_string(document).unwrap())
    }

    fn envelope_payload(&self, payload: String) -> Vec<u8> {
        let signature = hex(self
            .pair
            .sign(&manifest_signature_input(&payload).unwrap())
            .as_ref());
        serde_json::to_vec(&ManifestEnvelope {
            format_version: 1,
            key_id: "fixture".into(),
            payload,
            signature,
        })
        .unwrap()
    }

    fn verify(&self, document: &ManifestDocument) -> Result<VerifiedUpdate, UpdateError> {
        self.verifier.verify(&self.envelope(document), context())
    }
}

fn context() -> UpdateContext<'static> {
    UpdateContext {
        current_version: "0.1.0",
        channel: ReleaseChannel::Stable,
        target: TARGET,
        now: NOW,
    }
}

#[test]
fn current_version_still_requires_valid_signatures_time_and_target() {
    let fixture = Fixture::new();
    let mut document = fixture.document();
    document.version = "0.1.0+same-version".into();
    fixture.sign_packages(&mut document);
    let check = |document: &ManifestDocument| {
        fixture
            .verifier
            .check(&fixture.envelope(document), context())
    };
    assert!(matches!(check(&document), Ok(ReleaseCheck::Current)));
    assert!(matches!(
        fixture.verify(&document),
        Err(UpdateError::Version)
    ));

    let original = document.clone();
    document.packages[0].signature = "00".repeat(64);
    assert!(matches!(
        check(&document),
        Err(UpdateError::PackageSignature)
    ));
    document = original.clone();
    document.expires_at = NOW;
    assert!(matches!(check(&document), Err(UpdateError::Time)));
    document = original;
    document.packages[0].target = "x86_64-unknown-linux-gnu".into();
    document.packages[0].format = PackageFormat::Deb;
    fixture.sign_packages(&mut document);
    assert!(matches!(check(&document), Err(UpdateError::Target)));

    let mut envelope = fixture.envelope(&fixture.document());
    envelope[0] = b'!';
    assert!(matches!(
        fixture.verifier.check(&envelope, context()),
        Err(UpdateError::Envelope)
    ));
}

#[test]
fn a_signed_release_verifies_exact_payload_and_package_bytes() {
    let fixture = Fixture::new();
    let document = fixture.document();
    let release = fixture.verify(&document).unwrap();
    assert_eq!(release.version(), "0.2.0");
    assert_eq!(release.notes(), document.notes);
    assert_eq!(release.expires_at(), document.expires_at);
    assert_eq!(release.packages().len(), 1);
    let package = &release.packages()[0];
    assert_eq!(package.target(), TARGET);
    assert_eq!(package.format(), PackageFormat::Nsis);
    assert_eq!(package.url().as_str(), document.packages[0].url);
    assert_eq!(package.bytes(), CONTENT.len() as u64);
    assert_eq!(hex(package.sha256()), document.packages[0].sha256);
    package.verify_package(CONTENT, NOW).unwrap();

    let mut envelope: ManifestEnvelope =
        serde_json::from_slice(&fixture.envelope(&document)).unwrap();
    envelope.payload.insert(0, ' ');
    assert_eq!(
        fixture
            .verifier
            .verify(&serde_json::to_vec(&envelope).unwrap(), context())
            .err(),
        Some(UpdateError::ManifestSignature)
    );
}

#[test]
fn manifest_keys_cannot_replace_the_trust_root_or_confuse_signature_domains() {
    assert!(ManifestVerifier::new(vec![]).is_err());
    for id in ["", "key.with.dot", "key\nother", "密钥"] {
        assert!(TrustedKey::new(id.into(), [0; 32]).is_err());
    }
    assert!(
        ManifestVerifier::new(vec![
            TrustedKey::new("same".into(), [1; 32]).unwrap(),
            TrustedKey::new("same".into(), [2; 32]).unwrap(),
        ])
        .is_err()
    );
    let fixture = Fixture::new();
    let document = fixture.document();
    let data = fixture.envelope(&document);
    let other = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
    let verifier = ManifestVerifier::new(vec![
        TrustedKey::new(
            "fixture".into(),
            other.public_key().as_ref().try_into().unwrap(),
        )
        .unwrap(),
    ])
    .unwrap();
    assert_eq!(
        verifier.verify(&data, context()).err(),
        Some(UpdateError::ManifestSignature)
    );

    let mut envelope: ManifestEnvelope = serde_json::from_slice(&data).unwrap();
    envelope.key_id = "untrusted".into();
    assert_eq!(
        fixture
            .verifier
            .verify(&serde_json::to_vec(&envelope).unwrap(), context())
            .err(),
        Some(UpdateError::Trust)
    );
    envelope.key_id = "fixture".into();
    envelope.signature = hex(fixture.pair.sign(envelope.payload.as_bytes()).as_ref());
    assert_eq!(
        fixture
            .verifier
            .verify(&serde_json::to_vec(&envelope).unwrap(), context())
            .err(),
        Some(UpdateError::ManifestSignature)
    );
}

#[test]
fn validity_is_bounded_and_rechecked_when_package_content_is_verified() {
    let fixture = Fixture::new();
    for (published, expires) in [
        (NOW - 60, NOW),
        (NOW + 301, NOW + 3600),
        (NOW, NOW + MAX_VALIDITY + 1),
        (NOW + 100, NOW + 99),
    ] {
        let mut document = fixture.document();
        document.published_at = published;
        document.expires_at = expires;
        assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Time));
    }
    let mut document = fixture.document();
    document.published_at = NOW + 300;
    let release = fixture.verify(&document).unwrap();
    let package = &release.packages()[0];
    assert_eq!(
        package.verify_package(CONTENT, document.expires_at),
        Err(UpdateError::Time)
    );
    package
        .verify_package(CONTENT, document.expires_at - 1)
        .unwrap();
}

#[test]
fn channels_and_semantic_precedence_reject_downgrades_and_metadata_only_changes() {
    let fixture = Fixture::new();
    for release in [
        "0.0.9",
        "0.1.0",
        "0.1.0+repacked",
        "0.2.0-rc.1",
        "not-a-version",
    ] {
        let mut document = fixture.document();
        document.version = release.into();
        if parse_version(release).is_ok() {
            fixture.sign_packages(&mut document);
        }
        assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Version));
    }
    let mut document = fixture.document();
    document.channel = ReleaseChannel::Preview;
    document.version = "0.2.0-rc.2".into();
    fixture.sign_packages(&mut document);
    assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Channel));
    let preview = UpdateContext {
        channel: ReleaseChannel::Preview,
        current_version: "0.2.0-rc.1",
        ..context()
    };
    fixture
        .verifier
        .verify(&fixture.envelope(&document), preview)
        .unwrap();
    let same = UpdateContext {
        channel: ReleaseChannel::Preview,
        current_version: "0.2.0-rc.2+local",
        ..context()
    };
    assert_eq!(
        fixture
            .verifier
            .verify(&fixture.envelope(&document), same)
            .err(),
        Some(UpdateError::Version)
    );
}

#[test]
fn package_signatures_bind_size_digest_version_platform_and_format() {
    let fixture = Fixture::new();
    for change in 0..5 {
        let mut document = fixture.document();
        match change {
            0 => document.packages[0].bytes += 1,
            1 => document.packages[0].sha256 = hex(&[0; 32]),
            2 => document.version = "0.3.0".into(),
            3 => {
                document.packages[0].target = "aarch64-apple-darwin".into();
                document.packages[0].format = PackageFormat::Dmg;
            }
            _ => document.packages[0].format = PackageFormat::Zip,
        }
        assert_eq!(
            fixture.verify(&document).err(),
            Some(UpdateError::PackageSignature)
        );
    }
    let mut document = fixture.document();
    document.packages[0].signature = document.packages[0].sha256.repeat(2);
    assert_eq!(
        fixture.verify(&document).err(),
        Some(UpdateError::PackageSignature)
    );
}

#[test]
fn platform_selection_rejects_unsupported_formats_and_duplicate_packages() {
    let fixture = Fixture::new();
    let mut document = fixture.document();
    let mut mac = document.packages[0].clone();
    mac.target = "aarch64-apple-darwin".into();
    mac.format = PackageFormat::Dmg;
    document.packages.push(mac);
    fixture.sign_packages(&mut document);
    assert_eq!(fixture.verify(&document).unwrap().packages().len(), 1);
    let mac = fixture
        .verifier
        .verify(
            &fixture.envelope(&document),
            UpdateContext {
                target: "aarch64-apple-darwin",
                ..context()
            },
        )
        .unwrap();
    assert_eq!(mac.packages()[0].format(), PackageFormat::Dmg);
    assert_eq!(
        fixture
            .verifier
            .verify(
                &fixture.envelope(&document),
                UpdateContext {
                    target: "unknown",
                    ..context()
                }
            )
            .err(),
        Some(UpdateError::Target)
    );
    document.packages[0].format = PackageFormat::Dmg;
    assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Target));
    let mut document = fixture.document();
    document.packages.push(document.packages[0].clone());
    assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Metadata));
}

#[test]
fn untrusted_urls_and_metadata_do_not_reach_verified_objects_or_errors() {
    let fixture = Fixture::new();
    for url in [
        "http://example.test/a",
        "https://user:synthetic-password@example.test/a",
        "https://example.test/a#fragment",
        "file:///tmp/update",
        "not-a-url",
    ] {
        let mut document = fixture.document();
        document.packages[0].url = url.into();
        let error = fixture.verify(&document).err().unwrap();
        assert_eq!(error, UpdateError::Metadata);
        assert!(!error.to_string().contains(url));
        assert!(!format!("{error:?}").contains("synthetic-password"));
    }
    for change in 0..6 {
        let mut document = fixture.document();
        match change {
            0 => document.product = "another-product".into(),
            1 => document.notes = "x".repeat(4097),
            2 => document.notes = "hidden\0content".into(),
            3 => document.packages.clear(),
            4 => document.packages = vec![document.packages[0].clone(); 9],
            _ => document.packages[0].sha256 = "é".repeat(32),
        }
        assert_eq!(fixture.verify(&document).err(), Some(UpdateError::Metadata));
    }
    for bytes in [0, MAX_PACKAGE + 1] {
        let mut document = fixture.document();
        document.packages[0].bytes = bytes;
        assert_eq!(
            fixture.verify(&document).err(),
            Some(UpdateError::PackageSize)
        );
    }
}

#[test]
fn schema_limits_and_duplicate_fields_are_enforced_before_use() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture
            .verifier
            .verify(&vec![b' '; MAX_ENVELOPE + 1], context())
            .err(),
        Some(UpdateError::Envelope)
    );
    assert_eq!(
        manifest_signature_input(&"x".repeat(MAX_PAYLOAD + 1)).err(),
        Some(UpdateError::Envelope)
    );
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&fixture.envelope(&fixture.document())).unwrap();
    envelope["format_version"] = 2.into();
    assert_eq!(
        fixture
            .verifier
            .verify(&serde_json::to_vec(&envelope).unwrap(), context())
            .err(),
        Some(UpdateError::Envelope)
    );
    envelope["format_version"] = 1.into();
    envelope["public_key"] = "untrusted extra key".into();
    assert_eq!(
        fixture
            .verifier
            .verify(&serde_json::to_vec(&envelope).unwrap(), context())
            .err(),
        Some(UpdateError::Envelope)
    );

    let payload = serde_json::to_string(&fixture.document()).unwrap();
    let duplicate = payload.replacen('{', "{\"version\":\"0.9.0\",", 1);
    assert_eq!(
        fixture
            .verifier
            .verify(&fixture.envelope_payload(duplicate), context())
            .err(),
        Some(UpdateError::Metadata)
    );
    let extra = payload.replacen('{', "{\"unknown\":true,", 1);
    assert_eq!(
        fixture
            .verifier
            .verify(&fixture.envelope_payload(extra), context())
            .err(),
        Some(UpdateError::Metadata)
    );
}

struct Fragmented<'a> {
    source: &'a [u8],
    interrupt: bool,
}

impl Read for Fragmented<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if std::mem::take(&mut self.interrupt) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let length = output.len().min(3);
        self.source.read(&mut output[..length])
    }
}

struct Broken;
impl Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("synthetic private transport detail"))
    }
}

#[test]
fn streamed_verification_rejects_truncation_extra_bytes_corruption_and_read_failures() {
    let fixture = Fixture::new();
    let release = fixture.verify(&fixture.document()).unwrap();
    let package = &release.packages()[0];
    package
        .verify_package(
            Fragmented {
                source: CONTENT,
                interrupt: true,
            },
            NOW,
        )
        .unwrap();
    assert_eq!(
        package.verify_package(&CONTENT[..CONTENT.len() - 1], NOW),
        Err(UpdateError::PackageSize)
    );
    let mut extra = CONTENT.to_vec();
    extra.push(0);
    assert_eq!(
        package.verify_package(extra.as_slice(), NOW),
        Err(UpdateError::PackageSize)
    );
    let mut corrupt = CONTENT.to_vec();
    corrupt[0] ^= 1;
    assert_eq!(
        package.verify_package(corrupt.as_slice(), NOW),
        Err(UpdateError::PackageChecksum)
    );
    assert_eq!(package.verify_package(Broken, NOW), Err(UpdateError::Read));
}
