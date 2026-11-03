use super::*;
use crate::ftp::test_server::{Config, TestServer, checksum, fill};
use od_core::checksum::ChecksumError;
use od_core::secrets::SecretText;
use tokio_rustls::rustls;

mod proxy;
mod response_names;

const MIB: u64 = 1024 * 1024;

fn options(connections: usize) -> DownloadOptions {
    DownloadOptions {
        connections,
        max_retries: 0,
        ..Default::default()
    }
}

fn downloader() -> Downloader {
    Downloader::new(Arc::default())
}

#[tokio::test]
async fn ftp_and_ftps_replacements_preserve_the_original_until_verified() {
    use od_core::files::replacement::{OriginalFile, Replacement};
    for secure in [false, true] {
        let (acceptor, trust) = tls();
        let server = TestServer::start(Config {
            size: 4096,
            tls: secure.then_some(acceptor),
            ..Default::default()
        })
        .await
        .unwrap();
        let client = downloader().with_tls_config(trust);
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("replace.bin");
        std::fs::write(&destination, b"original FTP file").unwrap();
        let mut configuration = DownloadOptions {
            durable_completion: true,
            replacement: Some(Replacement::new(OriginalFile::read(&destination).unwrap()).unwrap()),
            checksum: Some(format!("sha256:{}", "0".repeat(64)).parse().unwrap()),
            ..options(2)
        };
        assert!(
            run(&client, &server, &destination, &configuration)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"original FTP file");
        configuration.checksum = None;
        assert!(matches!(
            run(&client, &server, &destination, &configuration)
                .await
                .unwrap(),
            Outcome::Completed { .. }
        ));
        assert_content(&destination, 4096);
    }
}

#[tokio::test]
async fn source_preview_uses_only_control_commands_for_ftp_and_ftps() {
    for secure in [false, true] {
        for verified in [false, true] {
            let (acceptor, trust) = tls();
            let server = TestServer::start(Config {
                size: 4096,
                hash: verified,
                tls: secure.then_some(acceptor),
                ..Default::default()
            })
            .await
            .unwrap();
            let client = downloader().with_tls_config(trust);
            let preview = client
                .preview(&server.url, &options(1), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(preview.file_name, "fixture.bin");
            assert_eq!(preview.total_bytes, Some(4096));
            assert_eq!(preview.supports_resume, verified);
            assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
            assert_eq!(server.stats.sent.load(Ordering::SeqCst), 0);
            assert_eq!(server.stats.tls_data.load(Ordering::SeqCst), 0);
            assert_eq!(
                server.stats.tls_controls.load(Ordering::SeqCst),
                u64::from(secure)
            );
        }
    }
}

fn assert_content(path: &Path, size: u64) {
    let actual = std::fs::read(path).unwrap();
    assert_eq!(actual.len() as u64, size);
    let mut expected = vec![0; size as usize];
    fill(0, &mut expected, 0);
    assert_eq!(actual, expected);
}

async fn run(
    client: &Downloader,
    server: &TestServer,
    path: &Path,
    options: &DownloadOptions,
) -> anyhow::Result<Outcome> {
    tokio::time::timeout(
        Duration::from_secs(20),
        client.download(
            &server.url,
            path,
            options,
            Arc::default(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("FTP fixture timed out")
}

#[tokio::test]
async fn verified_parallel_downloads_support_epsv_and_safe_pasv_fallback() {
    for epsv in [true, false] {
        for connections in [1, 4] {
            let size = 4 * MIB + 17;
            let server = TestServer::start(Config {
                size,
                epsv,
                spoof_pasv_ip: !epsv,
                ..Default::default()
            })
            .await
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("verified.bin");
            let result = run(&downloader(), &server, &path, &options(connections))
                .await
                .unwrap();
            assert!(
                matches!(result, Outcome::Completed { bytes, ranged: true, resumed_bytes: 0, .. } if bytes == size)
            );
            assert_content(&path, size);
            assert_eq!(
                server.stats.requests.load(Ordering::SeqCst) > 1,
                connections > 1
            );
            assert!(!sidecar(&path, META_SUFFIX).exists());
        }
    }
}

#[tokio::test]
async fn unverifiable_unseekable_unknown_size_and_empty_resources_use_a_single_retr() {
    for config in [
        Config {
            hash: false,
            ..Default::default()
        },
        Config {
            rest: false,
            ..Default::default()
        },
        Config {
            hash: false,
            size_command: false,
            mdtm: false,
            ..Default::default()
        },
        Config {
            size: 0,
            ..Default::default()
        },
    ] {
        let size = config.size;
        let server = TestServer::start(config).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("single.bin");
        assert!(matches!(
            run(&downloader(), &server, &path, &options(4))
                .await
                .unwrap(),
            Outcome::Completed { ranged: false, .. }
        ));
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
        assert_content(&path, size);
        assert!(!sidecar(&path, META_SUFFIX).exists());
    }
}

#[tokio::test]
async fn user_checksum_enables_verified_rest_without_server_hash_and_rejects_a_mismatch() {
    let size = 4 * MIB + 7;
    let server = TestServer::start(Config {
        size,
        hash: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    for valid in [true, false] {
        let path = directory
            .path()
            .join(if valid { "valid.bin" } else { "invalid.bin" });
        let expected = if valid {
            checksum(size, 0)
        } else {
            "0".repeat(64)
        };
        let options = DownloadOptions {
            checksum: Some(format!("sha256:{expected}").parse().unwrap()),
            ..options(4)
        };
        let result = run(&downloader(), &server, &path, &options).await;
        if valid {
            assert!(matches!(
                result.unwrap(),
                Outcome::Completed { ranged: true, .. }
            ));
            assert_content(&path, size);
        } else {
            assert!(matches!(
                result.unwrap_err().downcast_ref::<ChecksumError>(),
                Some(ChecksumError::Mismatch)
            ));
            assert!(!path.exists());
            assert!(sidecar(&path, PART_SUFFIX).exists());
            assert!(sidecar(&path, META_SUFFIX).exists());
        }
    }
}

async fn pause(
    client: &Downloader,
    server: &TestServer,
    destination: &Path,
    options: &DownloadOptions,
) -> u64 {
    let progress = Arc::new(Progress::default());
    let cancel = CancellationToken::new();
    let job = {
        let (client, url, path, options, progress, cancel) = (
            client.clone(),
            server.url.clone(),
            destination.to_owned(),
            options.clone(),
            progress.clone(),
            cancel.clone(),
        );
        tokio::spawn(async move {
            client
                .download(&url, &path, &options, progress, cancel)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while progress.completed.load(Ordering::Relaxed) < 2 * MIB {
            assert!(!job.is_finished(), "transfer finished before cancellation");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(result, Outcome::Cancelled { .. }));
    assert!(!destination.exists());
    assert_eq!(progress.active_connections.load(Ordering::SeqCst), 0);
    read_meta(&sidecar(destination, META_SUFFIX))
        .unwrap()
        .segments
        .iter()
        .map(|segment| segment.done - segment.start)
        .sum()
}

#[tokio::test]
async fn cancellation_and_refresh_preserve_verified_data_and_changed_resources_are_not_overwritten()
{
    let size = 8 * MIB;
    let mut server = TestServer::start(Config {
        size,
        bytes_per_second: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("resume.bin");
    let original = server.url.clone();
    let saved = pause(&downloader(), &server, &destination, &options(4)).await;
    assert!(saved >= 2 * MIB && saved < size);
    let part_before = std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap();
    let meta_before = std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap();
    server.url.set_path("/refreshed.bin");
    server.stats.version.store(1, Ordering::SeqCst);
    let refreshed = DownloadOptions {
        source_refreshed: true,
        ..options(4)
    };
    let error = run(&downloader(), &server, &destination, &refreshed)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<TransferError>(),
        Some(TransferError::SourceMismatch)
    ));
    assert_eq!(
        std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
        part_before
    );
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        meta_before
    );
    server.stats.version.store(0, Ordering::SeqCst);
    assert!(
        matches!(run(&downloader(), &server, &destination, &refreshed).await.unwrap(), Outcome::Completed { resumed_bytes, .. } if resumed_bytes == saved)
    );
    assert_content(&destination, size);
    assert!(
        server
            .stats
            .rest_offsets
            .lock()
            .unwrap()
            .iter()
            .any(|offset| *offset > 1)
    );
    assert_ne!(server.url, original);
}

#[tokio::test]
async fn adopted_ftp_checkpoint_keeps_its_bytes_until_the_remote_digest_matches() {
    let size = 8 * MIB;
    let server = TestServer::start(Config {
        size,
        bytes_per_second: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("adopted.bin");
    let saved = pause(&downloader(), &server, &destination, &options(4)).await;
    let data = std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap();
    let metadata = std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap();
    server.stats.version.store(1, Ordering::SeqCst);
    let strict = DownloadOptions {
        resume_only: true,
        ..options(4)
    };
    let error = run(&downloader(), &server, &destination, &strict)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<TransferError>(),
        Some(TransferError::SourceMismatch)
    ));
    assert_eq!(
        std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
        data
    );
    assert_eq!(
        std::fs::read(sidecar(&destination, META_SUFFIX)).unwrap(),
        metadata
    );
    server.stats.version.store(0, Ordering::SeqCst);
    assert!(
        matches!(run(&downloader(), &server, &destination, &strict).await.unwrap(), Outcome::Completed { resumed_bytes, restarted: false, .. } if resumed_bytes == saved)
    );
    assert_content(&destination, size);
}

#[tokio::test]
async fn interrupted_verified_streams_retry_from_written_offsets() {
    let size = 4 * MIB + 9;
    let server = TestServer::start(Config {
        size,
        disconnect_attempts: 1,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("retry.bin");
    let options = DownloadOptions {
        max_retries: 2,
        ..options(1)
    };
    run(&downloader(), &server, &destination, &options)
        .await
        .unwrap();
    assert_content(&destination, size);
    assert!(server.stats.requests.load(Ordering::SeqCst) >= 2);
    assert!(
        server
            .stats
            .rest_offsets
            .lock()
            .unwrap()
            .iter()
            .any(|offset| *offset > 1)
    );
}

#[tokio::test]
async fn ignored_rest_corrupt_payload_and_failed_completion_never_publish() {
    for config in [
        Config {
            ignore_rest: true,
            ..Default::default()
        },
        Config {
            corrupt_payload: true,
            ..Default::default()
        },
        Config {
            failed_completion: true,
            hash: false,
            ..Default::default()
        },
    ] {
        let server = TestServer::start(config).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("invalid.bin");
        assert!(
            run(&downloader(), &server, &destination, &options(4))
                .await
                .is_err()
        );
        assert!(!destination.exists());
        assert!(sidecar(&destination, PART_SUFFIX).exists());
    }
}

#[tokio::test]
async fn ftp_logins_have_path_scope_and_rejections_do_not_expose_passwords() {
    let mut server = TestServer::start(Config {
        size: MIB,
        credentials: Some(("fixture-user".into(), "fixture-password".into())),
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_path("/private/中文 文件.bin");
    let directory = tempfile::tempdir().unwrap();
    for (name, prefix, password, valid) in [
        ("valid.bin", "/private/", "fixture-password", true),
        ("wrong.bin", "/private/", "fixture-wrong-password", false),
        ("outside.bin", "/other/", "fixture-password", false),
    ] {
        let client = downloader().with_site_login(SiteCredentials {
            url_prefix: server.url.join(prefix).unwrap().into(),
            username: "fixture-user".into(),
            password: SecretText::new(password.into()),
        });
        let path = directory.path().join(name);
        let result = run(&client, &server, &path, &options(1)).await;
        if valid {
            result.unwrap();
            assert_content(&path, MIB);
        } else {
            let error = result.unwrap_err();
            assert!(!format!("{error:#?}").contains("fixture-"));
            assert!(matches!(
                error.downcast_ref::<TransferError>(),
                Some(TransferError::Authentication)
            ));
            assert!(!path.exists());
        }
    }
    assert!(
        server
            .stats
            .paths
            .lock()
            .unwrap()
            .iter()
            .all(|path| path == "/private/中文 文件.bin")
    );
}

#[tokio::test]
async fn completed_ftp_checkpoints_revalidate_the_last_byte_and_completion_reply() {
    let size = 2 * MIB + 29;
    let server = TestServer::start(Config {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("completed-checkpoint.bin");
    // A rejected user checksum leaves a genuine, fully written checkpoint.
    let rejected = DownloadOptions {
        checksum: Some(format!("sha256:{}", "0".repeat(64)).parse().unwrap()),
        ..options(1)
    };
    let error = run(&downloader(), &server, &destination, &rejected)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ChecksumError>(),
        Some(ChecksumError::Mismatch)
    ));
    let meta = read_meta(&sidecar(&destination, META_SUFFIX)).unwrap();
    assert_eq!(
        meta.segments
            .iter()
            .map(|segment| segment.done - segment.start)
            .sum::<u64>(),
        size
    );
    let original = std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap();
    server.stats.fail_completion.store(true, Ordering::SeqCst);
    let error = run(&downloader(), &server, &destination, &options(1))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<TransferError>(),
        Some(TransferError::FtpStatus(426))
    ));
    assert!(!destination.exists());
    assert_eq!(
        std::fs::read(sidecar(&destination, PART_SUFFIX)).unwrap(),
        original
    );
    server.stats.fail_completion.store(false, Ordering::SeqCst);
    assert!(
        matches!(run(&downloader(), &server, &destination, &options(1)).await.unwrap(), Outcome::Completed { resumed_bytes, .. } if resumed_bytes == size)
    );
    assert!(
        server
            .stats
            .rest_offsets
            .lock()
            .unwrap()
            .contains(&(size - 1))
    );
    assert_content(&destination, size);
}

fn tls() -> (tokio_rustls::TlsAcceptor, Arc<rustls::ClientConfig>) {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    let certificate = certified.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(server)),
        Arc::new(client),
    )
}

#[tokio::test]
async fn ftps_validates_both_control_and_data_tls_and_never_falls_back_to_plaintext() {
    let (acceptor, trusted) = tls();
    let (other_acceptor, wrong_trust) = tls();
    let size = 3 * MIB + 1;
    let server = TestServer::start(Config {
        size,
        tls: Some(acceptor.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let valid = directory.path().join("secure.bin");
    run(
        &downloader().with_tls_config(trusted.clone()),
        &server,
        &valid,
        &options(2),
    )
    .await
    .unwrap();
    assert_content(&valid, size);
    assert!(server.stats.tls_controls.load(Ordering::SeqCst) > 0);
    assert!(server.stats.tls_data.load(Ordering::SeqCst) > 0);
    let failed = directory.path().join("untrusted.bin");
    assert!(
        run(
            &downloader().with_tls_config(wrong_trust),
            &server,
            &failed,
            &options(1)
        )
        .await
        .is_err()
    );
    assert!(!failed.exists());
    let wrong_data = TestServer::start(Config {
        size,
        tls: Some(acceptor),
        data_tls: Some(other_acceptor),
        ..Default::default()
    })
    .await
    .unwrap();
    let failed = directory.path().join("untrusted-data.bin");
    assert!(
        run(
            &downloader().with_tls_config(trusted),
            &wrong_data,
            &failed,
            &options(1)
        )
        .await
        .is_err()
    );
    assert!(!failed.exists());
    assert_eq!(wrong_data.stats.tls_controls.load(Ordering::SeqCst), 1);
}

#[test]
fn ftp_url_arguments_reject_command_injection_and_embedded_credentials() {
    for source in [
        "ftp://user:password@example.test/file",
        "ftp://example.test/%0d%0aDELE%20file",
        "ftps://example.test/file?token=secret",
        "ftp://example.test:0/file",
    ] {
        assert!(remote_path(&Url::parse(source).unwrap()).is_err());
        assert!(od_core::model::validate_source(source).is_err());
    }
    assert_eq!(
        remote_path(&Url::parse("ftp://example.test/%E4%B8%AD%E6%96%87%20file.bin").unwrap())
            .unwrap(),
        "/中文 file.bin"
    );
    assert!(
        od_core::model::validate_source("ftps://EXAMPLE.test/file")
            .unwrap()
            .host_str()
            == Some("example.test")
    );
}
