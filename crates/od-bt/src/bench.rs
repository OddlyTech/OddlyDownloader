//! P0 benchmark profiles. Every run owns a fresh temporary data directory.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, DhtSessionConfig, ListenerMode,
    ListenerOptions, PeerConnectionOptions, Session, SessionOptions, generate_azereus_style,
    torrent_from_bytes,
};
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Stock,
    Trackers,
    Peers,
    Timeouts,
    Window,
    Fast,
}

impl Profile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Stock => "stock",
            Self::Trackers => "trackers",
            Self::Peers => "peers",
            Self::Timeouts => "timeouts",
            Self::Window => "window",
            Self::Fast => "fast",
        }
    }

    pub fn injects_trackers(self) -> bool {
        matches!(self, Self::Trackers | Self::Fast)
    }
}

pub struct BenchConfig {
    /// Magnet link or HTTP(S) URL of a torrent file. Never included in errors.
    pub source: String,
    pub profile: Profile,
    pub duration: Duration,
    /// Parent directory for unique temporary runs. Existing contents are preserved.
    pub output_dir: PathBuf,
    pub trackers: Vec<Url>,
    /// No listener or router changes unless explicitly requested.
    pub listen: Option<SocketAddr>,
    pub upnp: bool,
    pub utp: bool,
    pub cancel: CancellationToken,
}

#[derive(Debug, Default)]
pub struct BenchReport {
    pub profile: &'static str,
    pub metadata_after: Option<Duration>,
    pub first_peer_after: Option<Duration>,
    pub max_live_peers: u32,
    pub max_seen_peers: u32,
    pub steals: u32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub elapsed: Duration,
    pub peak_mib_per_sec: f64,
    pub cancelled: bool,
    pub finished: bool,
}

impl BenchReport {
    pub fn average_mib_per_sec(&self) -> f64 {
        if self.elapsed.is_zero() {
            return 0.0;
        }
        self.downloaded_bytes as f64 / 1_048_576.0 / self.elapsed.as_secs_f64()
    }
}

pub(crate) fn identity_options() -> SessionOptions {
    SessionOptions {
        peer_id: Some(generate_azereus_style(*b"OD", (0, 1, 0, 0))),
        client_name_and_version: Some(format!("OddlyDownloader/{}", env!("CARGO_PKG_VERSION"))),
        disable_local_service_discovery: true,
        persistence: None,
        ..Default::default()
    }
}

fn session_options(config: &BenchConfig) -> SessionOptions {
    let profile = config.profile;
    let mut options = SessionOptions {
        dht: Some(DhtSessionConfig {
            persistence: None,
            ..Default::default()
        }),
        cancellation_token: Some(config.cancel.child_token()),
        ..identity_options()
    };
    if profile.injects_trackers() {
        options.trackers = config.trackers.iter().cloned().collect();
    }
    if matches!(profile, Profile::Peers | Profile::Fast) {
        options.peer_limit = Some(200);
    }
    let timeouts = matches!(profile, Profile::Timeouts | Profile::Fast);
    let window = matches!(profile, Profile::Window | Profile::Fast);
    if timeouts || window {
        options.connect = Some(ConnectionOptions {
            peer_opts: Some(PeerConnectionOptions {
                connect_timeout: timeouts.then(|| Duration::from_secs(5)),
                read_write_timeout: timeouts.then(|| Duration::from_secs(10)),
                keep_alive_interval: None,
                max_request_window: window.then_some(256),
            }),
            ..Default::default()
        });
    }
    options.listen = config.listen.map(|listen_addr| ListenerOptions {
        listen_addr,
        mode: if config.utp {
            ListenerMode::TcpAndUtp
        } else {
            ListenerMode::TcpOnly
        },
        enable_upnp_port_forwarding: config.upnp,
        ..Default::default()
    });
    options
}

/// Stops the session on success, timeout, cancellation and ordinary errors.
/// Cleanup only removes the temporary directory created for this call.
pub async fn run(config: BenchConfig) -> anyhow::Result<BenchReport> {
    let url = Url::parse(&config.source).map_err(|_| anyhow!("invalid benchmark source"))?;
    if !matches!(url.scheme(), "http" | "https" | "magnet") {
        bail!("unsupported benchmark source scheme");
    }
    if (config.upnp || config.utp) && config.listen.is_none() {
        bail!("UPnP and uTP require an explicit listener address");
    }
    if config.duration.is_zero() {
        bail!("benchmark duration must be positive");
    }
    let options = session_options(&config);
    run_with_options(&config, options).await
}

async fn run_with_options(
    config: &BenchConfig,
    options: SessionOptions,
) -> anyhow::Result<BenchReport> {
    std::fs::create_dir_all(&config.output_dir).context("creating benchmark parent directory")?;
    let data = tempfile::Builder::new()
        .prefix("od-bt-run-")
        .tempdir_in(&config.output_dir)
        .context("creating isolated benchmark data directory")?;
    let session = Session::new_with_opts(data.path().to_owned(), options)
        .await
        .map_err(|_| anyhow!("creating benchmark session failed"))?;
    let outcome = measure(&session, config).await;
    session.stop().await;
    drop(session);
    let cleanup = data
        .close()
        .context("removing isolated benchmark data directory");
    let report = outcome?;
    cleanup?;
    Ok(report)
}

async fn measure(session: &Arc<Session>, config: &BenchConfig) -> anyhow::Result<BenchReport> {
    let started = Instant::now();
    let mut report = BenchReport {
        profile: config.profile.name(),
        ..Default::default()
    };
    let add = session.add_torrent(
        AddTorrent::from_url(&config.source),
        Some(AddTorrentOptions {
            overwrite: false,
            ..Default::default()
        }),
    );
    let handle = tokio::select! {
        biased;
        _ = config.cancel.cancelled() => { report.cancelled = true; None },
        result = tokio::time::timeout(config.duration, add) => match result {
            Ok(result) => Some(result.map_err(|_| anyhow!("adding benchmark torrent failed"))?
                .into_handle().context("benchmark torrent was not added")?),
            Err(_) => None,
        },
    };
    if let Some(handle) = handle {
        report.metadata_after = Some(started.elapsed());
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                biased;
                _ = config.cancel.cancelled() => { report.cancelled = true; break; },
                _ = ticker.tick() => {},
            }
            let stats = handle.stats();
            if stats.error.is_some() {
                bail!("benchmark torrent entered an error state");
            }
            report.downloaded_bytes = stats.progress_bytes;
            report.total_bytes = stats.total_bytes;
            report.finished = stats.finished;
            if let Some(live) = &stats.live {
                let peers = &live.snapshot.peer_stats;
                if peers.live > 0 && report.first_peer_after.is_none() {
                    report.first_peer_after = Some(started.elapsed());
                }
                report.max_live_peers = report.max_live_peers.max(peers.live);
                report.max_seen_peers = report.max_seen_peers.max(peers.seen);
                report.steals = peers.steals;
                report.peak_mib_per_sec = report.peak_mib_per_sec.max(live.download_speed.mbps);
            }
            if report.finished || started.elapsed() >= config.duration {
                break;
            }
        }
    }
    report.elapsed = started.elapsed();
    Ok(report)
}

/// Fetches bounded torrent metadata without exposing transport error URLs.
pub async fn bare_magnet_from_torrent_url(url: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| anyhow!("creating torrent metadata client failed"))?;
    let bytes = crate::trackers::fetch_bytes(&client, url, 16 * 1024 * 1024)
        .await
        .map_err(|message| anyhow!(message))?;
    let torrent = torrent_from_bytes(&bytes).map_err(|_| anyhow!("invalid torrent metadata"))?;
    Ok(format!(
        "magnet:?xt=urn:btih:{}",
        torrent.info_hash.as_string()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_change_only_the_named_tuning_and_always_use_our_identity() {
        for profile in [
            Profile::Stock,
            Profile::Trackers,
            Profile::Peers,
            Profile::Timeouts,
            Profile::Window,
            Profile::Fast,
        ] {
            let config = BenchConfig {
                source: String::new(),
                profile,
                duration: Duration::from_secs(1),
                output_dir: PathBuf::new(),
                trackers: vec![Url::parse("https://example.invalid/announce").unwrap()],
                listen: None,
                upnp: false,
                utp: false,
                cancel: CancellationToken::new(),
            };
            let options = session_options(&config);
            assert!(
                options
                    .client_name_and_version
                    .unwrap()
                    .starts_with("OddlyDownloader/")
            );
            assert_eq!(&options.peer_id.unwrap().0[..8], b"-OD0100-");
            assert!(options.listen.is_none());
            assert!(options.disable_local_service_discovery);
            assert_eq!(!options.trackers.is_empty(), profile.injects_trackers());
            assert_eq!(
                options.peer_limit,
                matches!(profile, Profile::Peers | Profile::Fast).then_some(200)
            );
            if let Some(connection) = options.connect {
                let peer = connection.peer_opts.unwrap();
                assert_eq!(
                    peer.connect_timeout.is_some(),
                    matches!(profile, Profile::Timeouts | Profile::Fast)
                );
                assert_eq!(
                    peer.max_request_window.is_some(),
                    matches!(profile, Profile::Window | Profile::Fast)
                );
            } else {
                assert!(matches!(
                    profile,
                    Profile::Stock | Profile::Trackers | Profile::Peers
                ));
            }
        }
    }

    #[tokio::test]
    async fn failed_and_cancelled_runs_preserve_existing_data_and_remove_their_scratch_directory() {
        let parent = tempfile::tempdir().unwrap();
        let marker = parent.path().join("existing-user-file");
        std::fs::write(&marker, b"must survive").unwrap();
        for cancelled in [false, true] {
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            let config = BenchConfig {
                source: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                profile: Profile::Stock,
                duration: Duration::from_secs(1),
                output_dir: parent.path().to_owned(),
                trackers: Vec::new(),
                listen: None,
                upnp: false,
                utp: false,
                cancel,
            };
            let options = SessionOptions {
                dht: None,
                disable_trackers: true,
                ..identity_options()
            };
            let result = run_with_options(&config, options).await;
            if cancelled {
                assert!(result.unwrap().cancelled);
            } else {
                assert!(result.is_err());
            }
            assert_eq!(std::fs::read(&marker).unwrap(), b"must survive");
            assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);
        }
    }
}
