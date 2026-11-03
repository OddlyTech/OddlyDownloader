use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, ValueEnum};
use od_bt::bench::{self, BenchConfig, BenchReport, Profile};
use od_bt::trackers;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Magnet link or HTTP(S) URL of a torrent file.
    source: String,
    /// Matrix tests each fast setting individually as well as stock and fast.
    #[arg(long, value_enum, default_value_t = ProfileArg::Both)]
    profile: ProfileArg,
    /// Seconds per run, including metadata resolution.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
    seconds: u64,
    /// Repeats per profile. Order rotates between rounds.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..=10))]
    runs: u32,
    /// Reduce a torrent URL to a bare magnet before running the profiles.
    #[arg(long)]
    bare: bool,
    /// Parent directory for unique temporary runs; existing data is preserved.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Explicit inbound address, for example 0.0.0.0:0. Disabled by default.
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Explicitly allow router port mapping for this benchmark only.
    #[arg(long, requires = "listen")]
    upnp: bool,
    /// Enable uTP in addition to TCP (requires an explicit inbound address).
    #[arg(long, requires = "listen")]
    utp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProfileArg {
    Stock,
    Trackers,
    Peers,
    Timeouts,
    Window,
    Fast,
    Both,
    Matrix,
}

impl ProfileArg {
    fn profiles(self) -> &'static [Profile] {
        match self {
            Self::Stock => &[Profile::Stock],
            Self::Trackers => &[Profile::Trackers],
            Self::Peers => &[Profile::Peers],
            Self::Timeouts => &[Profile::Timeouts],
            Self::Window => &[Profile::Window],
            Self::Fast => &[Profile::Fast],
            Self::Both => &[Profile::Stock, Profile::Fast],
            Self::Matrix => &[
                Profile::Stock,
                Profile::Trackers,
                Profile::Peers,
                Profile::Timeouts,
                Profile::Window,
                Profile::Fast,
            ],
        }
    }
}

pub async fn benchmark(args: BenchArgs) -> anyhow::Result<()> {
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_cancel.cancel();
        }
    });
    let outcome = run(args, cancel).await;
    signal.abort();
    let _ = signal.await;
    outcome
}

async fn run(args: BenchArgs, cancel: CancellationToken) -> anyhow::Result<()> {
    let source = if args.bare {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            source = bench::bare_magnet_from_torrent_url(&args.source) => source?,
        }
    } else {
        args.source
    };
    let out = args.out.unwrap_or_else(std::env::temp_dir);
    let profiles = args.profile.profiles();
    let extra = if profiles.iter().any(|profile| profile.injects_trackers()) {
        let (mut extra, _) = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            result = trackers::fetch_subscriptions(trackers::DEFAULT_SOURCES, Duration::from_secs(15)) => result,
        };
        if extra.is_empty() {
            extra = trackers::fallback_trackers();
        }
        extra
    } else {
        Vec::new()
    };
    eprintln!(
        "benchmark source: {}; extra trackers: {}",
        od_core::redact_source(&source),
        extra.len()
    );
    let mut reports = Vec::new();
    'rounds: for round in 0..args.runs {
        for index in 0..profiles.len() {
            if cancel.is_cancelled() {
                break 'rounds;
            }
            let profile = profiles[(index + round as usize) % profiles.len()];
            eprintln!(
                "running {} round {} for {} seconds",
                profile.name(),
                round + 1,
                args.seconds
            );
            let report = bench::run(BenchConfig {
                source: source.clone(),
                profile,
                duration: Duration::from_secs(args.seconds),
                output_dir: out.clone(),
                trackers: extra.clone(),
                listen: args.listen,
                upnp: args.upnp,
                utp: args.utp,
                cancel: cancel.clone(),
            })
            .await?;
            print_report(round + 1, &report);
            let cancelled = report.cancelled;
            reports.push((profile, report));
            if cancelled {
                break 'rounds;
            }
        }
    }
    for &profile in profiles {
        let samples: Vec<_> = reports
            .iter()
            .filter(|(kind, report)| *kind == profile && !report.cancelled)
            .map(|(_, report)| report)
            .collect();
        if samples.is_empty() {
            continue;
        }
        let metadata: Vec<_> = samples
            .iter()
            .filter_map(|report| report.metadata_after)
            .collect();
        let metadata_mean = (!metadata.is_empty()).then(|| {
            metadata.iter().map(Duration::as_secs_f64).sum::<f64>() / metadata.len() as f64
        });
        println!(
            "{}",
            json!({
                "event":"bt_summary", "profile":profile.name(), "runs":samples.len(),
                "metadata_resolved":metadata.len(), "mean_metadata_seconds":metadata_mean,
                "mean_mib_per_second":samples.iter().map(|report| report.average_mib_per_sec()).sum::<f64>() / samples.len() as f64,
                "inbound":args.listen.is_some(), "upnp":args.upnp, "utp":args.utp,
            })
        );
    }
    Ok(())
}

fn print_report(round: u32, report: &BenchReport) {
    println!(
        "{}",
        json!({
            "event":"bt_run", "round":round, "profile":report.profile,
            "metadata_seconds":report.metadata_after.map(|duration| duration.as_secs_f64()),
            "first_peer_seconds":report.first_peer_after.map(|duration| duration.as_secs_f64()),
            "max_live_peers":report.max_live_peers, "max_seen_peers":report.max_seen_peers,
            "steals":report.steals, "downloaded_bytes":report.downloaded_bytes, "total_bytes":report.total_bytes,
            "elapsed_seconds":report.elapsed.as_secs_f64(), "mean_mib_per_second":report.average_mib_per_sec(),
            "peak_mib_per_second":report.peak_mib_per_sec, "cancelled":report.cancelled, "finished":report.finished,
        })
    );
}
