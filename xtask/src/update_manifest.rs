//! Offline release signing. Private key bytes never become command arguments or log text.

use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail};
use od_core::update::{
    ManifestDocument, ManifestEnvelope, ManifestVerifier, PackageDocument, PackageFormat,
    ReleaseChannel, TrustedKey, UpdateContext, manifest_signature_input, package_signature_input,
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    key_id: String,
    previous_version: String,
    channel: ReleaseChannel,
    version: String,
    published_at: u64,
    expires_at: u64,
    notes: String,
    packages: Vec<LocalPackage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalPackage {
    file: String,
    target: String,
    format: PackageFormat,
    url: String,
}

pub fn sign(plan: &Path, key_file: &Path, package_dir: &Path, out: &Path) -> anyhow::Result<()> {
    if out.try_exists()? {
        bail!("update output already exists");
    }
    let plan: Plan = serde_json::from_slice(&read_bounded(plan, 96 * 1024)?)
        .map_err(|_| anyhow::anyhow!("invalid release plan"))?;
    if plan.packages.is_empty() || plan.packages.len() > 8 {
        bail!("release plan must contain 1 to 8 packages");
    }
    let private = read_bounded(key_file, 16 * 1024)?;
    let pair = Ed25519KeyPair::from_pkcs8(&private)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 PKCS#8 key file"))?;
    let verifier = ManifestVerifier::new(vec![TrustedKey::new(
        plan.key_id.clone(),
        pair.public_key().as_ref().try_into().unwrap(),
    )?])?;
    let root = fs::canonicalize(package_dir).context("package directory is unavailable")?;
    let mut packages = Vec::new();
    for package in plan.packages {
        let (bytes, digest) = package_digest(&root, &package.file)?;
        let signed = package_signature_input(
            &plan.version,
            &package.target,
            package.format,
            bytes,
            &digest,
        )?;
        packages.push(PackageDocument {
            target: package.target,
            format: package.format,
            url: package.url,
            bytes,
            sha256: hex(&digest),
            signature: hex(pair.sign(&signed).as_ref()),
        });
    }
    let target = packages[0].target.clone();
    let document = ManifestDocument {
        product: "OddlyDownloader".into(),
        channel: plan.channel,
        version: plan.version,
        published_at: plan.published_at,
        expires_at: plan.expires_at,
        notes: plan.notes,
        packages,
    };
    let payload = serde_json::to_string(&document)?;
    let signature = hex(pair.sign(&manifest_signature_input(&payload)?).as_ref());
    let envelope = serde_json::to_vec_pretty(&ManifestEnvelope {
        format_version: 1,
        key_id: plan.key_id,
        payload,
        signature,
    })?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    verifier.verify(
        &envelope,
        UpdateContext {
            current_version: &plan.previous_version,
            channel: document.channel,
            target: &target,
            now,
        },
    )?;
    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::Builder::new()
        .prefix(".od-update-sign-")
        .tempfile_in(parent)?;
    temporary.write_all(&envelope)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(out)
        .map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn read_bounded(path: &Path, limit: u64) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let file = fs::File::open(path).context("signing input could not be opened")?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        bail!("signing input is not a bounded regular file");
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("signing input grew beyond its limit");
    }
    Ok(bytes)
}

fn package_digest(root: &Path, relative: &str) -> anyhow::Result<(u64, [u8; 32])> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("package path must stay inside the package directory");
    }
    let path = fs::canonicalize(root.join(relative)).context("package file is unavailable")?;
    if !path.starts_with(root) {
        bail!("package path leaves the package directory");
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(1);
    }
    let mut file = options
        .open(path)
        .context("package file could not be opened exclusively for reading")?;
    let before = file.metadata()?;
    if !before.is_file() || before.len() == 0 || before.len() > 1024 * 1024 * 1024 {
        bail!("package size is outside the supported range");
    }
    let mut digest = Sha256::new();
    let mut count = 0_u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if read == 0 {
            break;
        }
        count += read as u64;
        if count > before.len() {
            bail!("package changed while hashing");
        }
        digest.update(&buffer[..read]);
    }
    let after = file.metadata()?;
    if count != before.len()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
    {
        bail!("package changed while hashing");
    }
    Ok((count, digest.finalize().into()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        temporary: tempfile::TempDir,
        public: [u8; 32],
        now: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let temporary = tempfile::tempdir().unwrap();
            let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
            let pair = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
            fs::write(temporary.path().join("fixture-key.pk8"), key.as_ref()).unwrap();
            fs::create_dir(temporary.path().join("packages")).unwrap();
            fs::write(
                temporary.path().join("packages/package.exe"),
                b"offline fixture",
            )
            .unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let plan = json!({
                "key_id": "fixture", "previous_version": "0.1.0", "channel": "stable",
                "version": "0.2.0", "published_at": now - 60, "expires_at": now + 3600,
                "notes": "签名工具离线夹具", "packages": [{
                    "file": "package.exe", "target": "x86_64-pc-windows-msvc", "format": "nsis",
                    "url": "https://updates.example.test/package.exe"
                }]
            });
            fs::write(
                temporary.path().join("plan.json"),
                serde_json::to_vec(&plan).unwrap(),
            )
            .unwrap();
            Self {
                temporary,
                public: pair.public_key().as_ref().try_into().unwrap(),
                now,
            }
        }

        fn sign(&self) -> anyhow::Result<()> {
            let root = self.temporary.path();
            sign(
                &root.join("plan.json"),
                &root.join("fixture-key.pk8"),
                &root.join("packages"),
                &root.join("manifest.json"),
            )
        }
    }

    #[test]
    fn generated_release_verifies_with_only_the_public_key_and_preserves_existing_output() {
        let fixture = Fixture::new();
        fixture.sign().unwrap();
        let path = fixture.temporary.path().join("manifest.json");
        let encoded = fs::read(&path).unwrap();
        let verifier = ManifestVerifier::new(vec![
            TrustedKey::new("fixture".into(), fixture.public).unwrap(),
        ])
        .unwrap();
        let release = verifier
            .verify(
                &encoded,
                UpdateContext {
                    current_version: "0.1.0",
                    channel: ReleaseChannel::Stable,
                    target: "x86_64-pc-windows-msvc",
                    now: fixture.now,
                },
            )
            .unwrap();
        release.packages()[0]
            .verify_package(b"offline fixture".as_slice(), fixture.now)
            .unwrap();
        assert!(
            release.packages()[0]
                .verify_package(b"changed fixture".as_slice(), fixture.now)
                .is_err()
        );
        assert!(fixture.sign().is_err());
        assert_eq!(fs::read(path).unwrap(), encoded);
        assert!(!String::from_utf8(encoded).unwrap().contains("fixture-key"));
    }

    #[test]
    fn signing_rejects_escaped_paths_expired_plans_and_invalid_keys_without_output() {
        for case in 0..3 {
            let fixture = Fixture::new();
            let root = fixture.temporary.path();
            let plan_path = root.join("plan.json");
            let mut plan: serde_json::Value =
                serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
            match case {
                0 => plan["packages"][0]["file"] = "../fixture-key.pk8".into(),
                1 => plan["expires_at"] = fixture.now.into(),
                _ => fs::write(root.join("fixture-key.pk8"), b"not a signing key").unwrap(),
            }
            fs::write(plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
            assert!(fixture.sign().is_err());
            assert!(!root.join("manifest.json").exists());
        }
    }
}
