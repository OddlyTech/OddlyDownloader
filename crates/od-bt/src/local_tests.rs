//! Loopback transfers use no DHT, trackers, multicast, persistence or UPnP.

use std::time::Duration;

use anyhow::Context as _;
use librqbit::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, CreateTorrentOptions, ListenerMode,
    ListenerOptions, Session, SessionOptions,
};

fn options(mode: ListenerMode) -> SessionOptions {
    SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        ipv4_only: true,
        runtime_worker_threads: Some(2),
        listen: Some(ListenerOptions {
            mode,
            listen_addr: ([127, 0, 0, 1], 0).into(),
            ipv4_only: true,
            enable_upnp_port_forwarding: false,
            ..Default::default()
        }),
        connect: Some(ConnectionOptions {
            enable_tcp: mode.tcp_enabled(),
            ..Default::default()
        }),
        ..crate::bench::identity_options()
    }
}

async fn transfer(mode: ListenerMode) -> anyhow::Result<()> {
    let seed_dir = tempfile::tempdir()?;
    let receive_dir = tempfile::tempdir()?;
    let mut expected = vec![0_u8; 2 * 1024 * 1024 + 117];
    od_http::test_server::fill_content(0, &mut expected);
    let source = seed_dir.path().join("fixture.bin");
    std::fs::write(&source, &expected)?;
    let seed = Session::new_with_opts(seed_dir.path().to_owned(), options(mode)).await?;
    let receiver = match Session::new_with_opts(receive_dir.path().to_owned(), options(mode)).await
    {
        Ok(session) => session,
        Err(error) => {
            seed.stop().await;
            return Err(error);
        }
    };
    let result = async {
        let (torrent, seed_handle) = seed
            .create_and_serve_torrent(
                &source,
                CreateTorrentOptions {
                    piece_length: Some(64 * 1024),
                    ..Default::default()
                },
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(30), seed_handle.wait_until_completed()).await??;
        let address = seed
            .listen_addr()
            .context("loopback listener did not start")?;
        assert!(address.ip().is_loopback());
        let download = receiver
            .add_torrent(
                AddTorrent::TorrentFileBytes(torrent.as_bytes()?),
                Some(AddTorrentOptions {
                    initial_peers: Some(vec![address]),
                    overwrite: false,
                    disable_trackers: true,
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("loopback torrent was not added")?;
        tokio::time::timeout(Duration::from_secs(30), download.wait_until_completed()).await??;
        assert_eq!(download.stats().progress_bytes, expected.len() as u64);
        assert_eq!(
            std::fs::read(receive_dir.path().join("fixture.bin"))?,
            expected
        );
        assert_eq!(std::fs::read(&source)?, expected);
        anyhow::Ok(())
    }
    .await;
    tokio::join!(seed.stop(), receiver.stop());
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_transfer_and_verify_over_tcp_only() {
    transfer(ListenerMode::TcpOnly).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_transfer_and_verify_over_utp_without_tcp_fallback() {
    transfer(ListenerMode::UtpOnly).await.unwrap();
}
