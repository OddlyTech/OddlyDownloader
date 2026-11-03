//! Reproducible HTTP experiments. Reports are machine-readable JSON.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context as _, bail};
use clap::Args;
use od_http::test_server::{ServerConfig, TestServer, content_byte};
use od_http::{DownloadOptions, Outcome, Progress};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// HTTP(S) URL; query strings are never included in reports.
    source: String,
    /// Target file. Existing completed files are never overwritten.
    #[arg(long)]
    out: PathBuf,
    /// Fixed connection count, from 1 to 32.
    #[arg(long, default_value_t = 4)]
    connections: usize,
    #[arg(long, default_value_t = 5)]
    retries: u32,
    /// Ignore proxy configuration (useful for local fixtures).
    #[arg(long)]
    no_proxy: bool,
    /// Verify the completed file: md5:<hex>, sha1:<hex> or sha256:<hex>.
    #[arg(long)]
    checksum: Option<od_core::checksum::Checksum>,
    #[arg(long, value_enum, default_value = "sparse")]
    allocation: crate::managed::AllocationArg,
}

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Synthetic resource size in MiB.
    #[arg(long, default_value_t = 64)]
    mib: u64,
    /// Per-connection limit in MiB/s.
    #[arg(long, default_value_t = 4)]
    rate_mib: u64,
    /// Runs for each connection count; order alternates to reduce bias.
    #[arg(long, default_value_t = 3)]
    runs: u32,
    /// Parent for disposable benchmark directories.
    #[arg(long)]
    temp_dir: Option<PathBuf>,
    /// Compare storage modes without changing the transfer or retry limits.
    #[arg(long, value_enum, default_value = "sparse")]
    allocation: crate::managed::AllocationArg,
}

#[derive(Serialize)]
struct TransferReport {
    #[serde(flatten)]
    outcome: Outcome,
    elapsed_seconds: f64,
    received_bytes: u64,
    checkpoint_count: u64,
    checkpoint_seconds: f64,
    data_sync_seconds: f64,
    metadata_sync_seconds: f64,
    checkpoint_replace_seconds: f64,
}

pub async fn download(args: DownloadArgs) -> anyhow::Result<()> {
    let url = url::Url::parse(&args.source).map_err(|_| anyhow::anyhow!("invalid HTTP URL"))?;
    let mut builder = od_http::client_builder();
    if args.no_proxy {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|_| anyhow::anyhow!("creating HTTP client failed"))?;
    let options = DownloadOptions {
        connections: args.connections,
        max_retries: args.retries,
        checksum: args.checksum,
        mark_origin: true,
        allocation: args.allocation.into(),
        ..Default::default()
    };
    let progress = Arc::new(Progress::default());
    let cancel = CancellationToken::new();
    let signal = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        })
    };
    let started = Instant::now();
    let result =
        od_http::download(&client, &url, &args.out, &options, progress.clone(), cancel).await;
    signal.abort();
    let _ = signal.await;
    let report = TransferReport {
        outcome: result?,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        received_bytes: progress.received.load(Ordering::Relaxed),
        checkpoint_count: progress.checkpoints.commits.load(Ordering::Relaxed),
        checkpoint_seconds: progress.checkpoints.sync_nanos.load(Ordering::Relaxed) as f64 / 1e9,
        data_sync_seconds: progress.checkpoints.data_sync_nanos.load(Ordering::Relaxed) as f64
            / 1e9,
        metadata_sync_seconds: progress
            .checkpoints
            .metadata_sync_nanos
            .load(Ordering::Relaxed) as f64
            / 1e9,
        checkpoint_replace_seconds: progress.checkpoints.replace_nanos.load(Ordering::Relaxed)
            as f64
            / 1e9,
    };
    print_json(&report)
}

#[derive(Serialize)]
struct Sample {
    run: u32,
    connections: usize,
    elapsed_seconds: f64,
    mib_per_second: f64,
    received_bytes: u64,
    verified: bool,
    checkpoint_count: u64,
    checkpoint_seconds: f64,
    data_sync_seconds: f64,
    metadata_sync_seconds: f64,
    checkpoint_replace_seconds: f64,
}

#[derive(Serialize)]
struct BenchmarkReport {
    allocation: od_core::model::Allocation,
    resource_bytes: u64,
    per_connection_bytes_per_second: u64,
    runs_per_case: u32,
    samples: Vec<Sample>,
    single_mean_mib_per_second: f64,
    eight_mean_mib_per_second: f64,
    speedup: f64,
}

pub async fn benchmark(args: BenchArgs) -> anyhow::Result<()> {
    if !(1..=4096).contains(&args.mib)
        || !(1..=1024).contains(&args.rate_mib)
        || !(1..=20).contains(&args.runs)
    {
        bail!("mib must be 1..=4096, rate-mib 1..=1024 and runs 1..=20");
    }
    let directory = match args.temp_dir {
        Some(parent) => tempfile::Builder::new()
            .prefix("od-http-bench-")
            .tempdir_in(parent)?,
        None => tempfile::Builder::new()
            .prefix("od-http-bench-")
            .tempdir()?,
    };
    let size = args.mib * MIB;
    let rate = args.rate_mib * MIB;
    let client = od_http::client_builder().no_proxy().build()?;
    let mut samples = Vec::new();
    for run in 1..=args.runs {
        let order = if run % 2 == 1 { [1, 8] } else { [8, 1] };
        for connections in order {
            eprintln!("HTTP sample {run}/{}: {connections} connections", args.runs);
            let server = TestServer::start(ServerConfig {
                size,
                per_connection_bps: Some(rate),
                ..Default::default()
            })
            .await?;
            let dest = directory
                .path()
                .join(format!("sample-{run}-{connections}.bin"));
            let progress = Arc::new(Progress::default());
            let options = DownloadOptions {
                connections,
                allocation: args.allocation.into(),
                ..Default::default()
            };
            let started = Instant::now();
            let result = od_http::download(
                &client,
                &server.url,
                &dest,
                &options,
                progress.clone(),
                CancellationToken::new(),
            )
            .await?;
            let elapsed = started.elapsed().as_secs_f64();
            if !matches!(result, Outcome::Completed { bytes, .. } if bytes == size) {
                bail!("benchmark download did not complete");
            }
            let path = dest.clone();
            tokio::task::spawn_blocking(move || verify_fixture(&path, size)).await??;
            samples.push(Sample {
                run,
                connections,
                elapsed_seconds: elapsed,
                mib_per_second: args.mib as f64 / elapsed,
                received_bytes: progress.received.load(Ordering::Relaxed),
                verified: true,
                checkpoint_count: progress.checkpoints.commits.load(Ordering::Relaxed),
                checkpoint_seconds: progress.checkpoints.sync_nanos.load(Ordering::Relaxed) as f64
                    / 1e9,
                data_sync_seconds: progress.checkpoints.data_sync_nanos.load(Ordering::Relaxed)
                    as f64
                    / 1e9,
                metadata_sync_seconds: progress
                    .checkpoints
                    .metadata_sync_nanos
                    .load(Ordering::Relaxed) as f64
                    / 1e9,
                checkpoint_replace_seconds: progress
                    .checkpoints
                    .replace_nanos
                    .load(Ordering::Relaxed) as f64
                    / 1e9,
            });
            tokio::fs::remove_file(dest).await?;
        }
    }
    let mean = |connections| {
        samples
            .iter()
            .filter(|sample| sample.connections == connections)
            .map(|sample| sample.mib_per_second)
            .sum::<f64>()
            / f64::from(args.runs)
    };
    let single = mean(1);
    let eight = mean(8);
    print_json(&BenchmarkReport {
        allocation: args.allocation.into(),
        resource_bytes: size,
        per_connection_bytes_per_second: rate,
        runs_per_case: args.runs,
        samples,
        single_mean_mib_per_second: single,
        eight_mean_mib_per_second: eight,
        speedup: eight / single,
    })
}

fn verify_fixture(path: &Path, size: u64) -> anyhow::Result<()> {
    let mut file = std::fs::File::open(path).context("opening benchmark result")?;
    if file.metadata()?.len() != size {
        bail!("benchmark output length differs");
    }
    let mut offset = 0;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        for (index, byte) in buffer[..read].iter().enumerate() {
            if *byte != content_byte(offset + index as u64) {
                bail!(
                    "benchmark output differs at offset {}",
                    offset + index as u64
                );
            }
        }
        offset += read as u64;
    }
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}
