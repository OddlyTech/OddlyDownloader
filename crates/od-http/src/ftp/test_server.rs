//! Loopback-only FTP fixtures. No external daemon, certificates or network required.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

pub struct Config {
    pub size: u64,
    pub hash: bool,
    pub rest: bool,
    pub size_command: bool,
    pub mdtm: bool,
    pub epsv: bool,
    pub spoof_pasv_ip: bool,
    pub credentials: Option<(String, String)>,
    pub tls: Option<tokio_rustls::TlsAcceptor>,
    pub data_tls: Option<tokio_rustls::TlsAcceptor>,
    pub bytes_per_second: u64,
    pub disconnect_attempts: u64,
    pub disconnect_after: u64,
    pub corrupt_payload: bool,
    pub ignore_rest: bool,
    pub failed_completion: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            size: 4 * 1024 * 1024 + 17,
            hash: true,
            rest: true,
            size_command: true,
            mdtm: true,
            epsv: true,
            spoof_pasv_ip: false,
            credentials: None,
            tls: None,
            data_tls: None,
            bytes_per_second: 0,
            disconnect_attempts: 0,
            disconnect_after: 512 * 1024,
            corrupt_payload: false,
            ignore_rest: false,
            failed_completion: false,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub version: AtomicU64,
    pub fail_completion: AtomicBool,
    pub requests: AtomicU64,
    pub sent: AtomicU64,
    pub active_controls: AtomicUsize,
    pub peak_controls: AtomicUsize,
    pub tls_controls: AtomicU64,
    pub tls_data: AtomicU64,
    pub logins: AtomicU64,
    pub rest_offsets: std::sync::Mutex<Vec<u64>>,
    pub paths: std::sync::Mutex<Vec<String>>,
}

pub struct TestServer {
    pub url: Url,
    pub stats: Arc<Stats>,
    task: JoinHandle<()>,
}

impl TestServer {
    pub async fn start(config: Config) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let scheme = if config.tls.is_some() { "ftps" } else { "ftp" };
        let url = Url::parse(&format!(
            "{scheme}://{}/fixture.bin",
            listener.local_addr()?
        ))
        .map_err(io::Error::other)?;
        let stats = Arc::new(Stats::default());
        let shared_stats = stats.clone();
        let config = Arc::new(config);
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break; };
                        let config = config.clone();
                        let stats = shared_stats.clone();
                        sessions.spawn(async move { let _ = serve(Box::new(socket), config, stats).await; });
                    }
                    _ = sessions.join_next(), if !sessions.is_empty() => {},
                }
            }
        });
        Ok(Self { url, stats, task })
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}
type Stream = Box<dyn Socket>;

struct Active(Arc<Stats>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active_controls.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn reply(stream: &mut BufReader<Stream>, text: &str) -> io::Result<()> {
    stream.get_mut().write_all(text.as_bytes()).await?;
    stream.get_mut().flush().await
}

async fn serve(socket: Stream, config: Arc<Config>, stats: Arc<Stats>) -> io::Result<()> {
    let count = stats.active_controls.fetch_add(1, Ordering::SeqCst) + 1;
    stats.peak_controls.fetch_max(count, Ordering::SeqCst);
    let _active = Active(stats.clone());
    let mut stream = BufReader::new(socket);
    reply(&mut stream, "220 OddlyDownloader local FTP fixture\r\n").await?;
    let mut line = String::new();
    let mut username = String::new();
    let mut logged_in = false;
    let mut protected = false;
    let mut secured = false;
    let mut binary = false;
    let mut offset = 0;
    let mut passive = None;
    loop {
        line.clear();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line.len() > 20 * 1024 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        let (command, argument) = line.split_once(' ').unwrap_or((line, ""));
        match command {
            "AUTH" if !secured && argument == "TLS" && config.tls.is_some() => {
                reply(&mut stream, "234 Proceed with TLS\r\n").await?;
                let socket = config
                    .tls
                    .as_ref()
                    .expect("configured TLS")
                    .accept(stream.into_inner())
                    .await?;
                stream = BufReader::new(Box::new(socket));
                secured = true;
                stats.tls_controls.fetch_add(1, Ordering::SeqCst);
            }
            "PBSZ" if secured && argument == "0" => reply(&mut stream, "200 PBSZ\r\n").await?,
            "PROT" if secured && argument == "P" => {
                protected = true;
                reply(&mut stream, "200 PROT\r\n").await?;
            }
            "USER" => {
                username = argument.to_owned();
                reply(&mut stream, "331 Password required\r\n").await?;
            }
            "PASS" => {
                logged_in = if let Some((user, password)) = &config.credentials {
                    username == *user && argument == *password
                } else {
                    username == "anonymous"
                };
                if config.tls.is_some() && !secured {
                    logged_in = false;
                }
                if logged_in {
                    stats.logins.fetch_add(1, Ordering::SeqCst);
                    reply(&mut stream, "230 Logged in\r\n").await?;
                } else {
                    // Deliberately echo synthetic input to exercise error redaction.
                    reply(
                        &mut stream,
                        &format!("530 Invalid fixture password {argument}\r\n"),
                    )
                    .await?;
                }
            }
            "QUIT" => {
                reply(&mut stream, "221 Bye\r\n").await?;
                return Ok(());
            }
            _ if !logged_in => reply(&mut stream, "530 Login required\r\n").await?,
            "TYPE" if argument == "I" => {
                binary = true;
                reply(&mut stream, "200 Binary\r\n").await?;
            }
            "SIZE" if config.size_command => {
                reply(&mut stream, &format!("213 {}\r\n", config.size)).await?
            }
            "MDTM" if config.mdtm => {
                let seconds = stats.version.load(Ordering::SeqCst) % 60;
                reply(&mut stream, &format!("213 202610310000{seconds:02}\r\n")).await?;
            }
            "OPTS" if config.hash && argument == "HASH SHA-256" => {
                reply(&mut stream, "200 SHA-256\r\n").await?
            }
            "HASH" if config.hash => {
                let digest = checksum(config.size, stats.version.load(Ordering::SeqCst));
                reply(&mut stream, &format!("213 {digest}\r\n")).await?;
            }
            "REST" if config.rest => {
                offset = argument.parse::<u64>().map_err(io::Error::other)?;
                if offset > 0 {
                    stats
                        .rest_offsets
                        .lock()
                        .expect("REST offsets")
                        .push(offset);
                }
                reply(&mut stream, "350 Restart accepted\r\n").await?;
            }
            "EPSV" | "PASV" if command != "EPSV" || config.epsv => {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                passive = Some(listener);
                if command == "EPSV" {
                    reply(
                        &mut stream,
                        &format!("229 Entering Extended Passive Mode (|||{port}|)\r\n"),
                    )
                    .await?;
                } else {
                    let ip = if config.spoof_pasv_ip {
                        "203,0,113,99"
                    } else {
                        "127,0,0,1"
                    };
                    reply(
                        &mut stream,
                        &format!(
                            "227 Entering Passive Mode ({ip},{},{})\r\n",
                            port / 256,
                            port % 256
                        ),
                    )
                    .await?;
                }
            }
            "RETR" if binary && (!secured || protected) => {
                let Some(listener) = passive.take() else {
                    reply(&mut stream, "425 Passive mode required\r\n").await?;
                    continue;
                };
                let request = stats.requests.fetch_add(1, Ordering::SeqCst);
                stats.paths.lock().expect("paths").push(argument.to_owned());
                reply(&mut stream, "150 Opening data connection\r\n").await?;
                let (socket, _) = listener.accept().await?;
                let mut data: Stream = if protected {
                    let tls = config
                        .data_tls
                        .as_ref()
                        .or(config.tls.as_ref())
                        .expect("data TLS");
                    let socket = tls.accept(socket).await?;
                    stats.tls_data.fetch_add(1, Ordering::SeqCst);
                    Box::new(socket)
                } else {
                    Box::new(socket)
                };
                let start = if config.ignore_rest { 0 } else { offset };
                offset = 0;
                let result = send_data(&mut data, &config, &stats, start, request).await;
                let _ = data.shutdown().await;
                drop(data);
                if result.is_err()
                    || config.failed_completion
                    || stats.fail_completion.load(Ordering::SeqCst)
                {
                    reply(&mut stream, "426 Data transfer failed\r\n").await?;
                } else {
                    reply(&mut stream, "226 Transfer complete\r\n").await?;
                }
            }
            "NOOP" => reply(&mut stream, "200 OK\r\n").await?,
            _ => reply(&mut stream, "502 Unsupported\r\n").await?,
        }
    }
}

async fn send_data(
    stream: &mut Stream,
    config: &Config,
    stats: &Stats,
    start: u64,
    request: u64,
) -> io::Result<()> {
    let version = stats.version.load(Ordering::SeqCst) + u64::from(config.corrupt_payload);
    let mut position = start;
    let mut buffer = vec![0; 64 * 1024];
    while position < config.size {
        let count = (config.size - position).min(buffer.len() as u64) as usize;
        fill(position, &mut buffer[..count], version);
        stream.write_all(&buffer[..count]).await?;
        stream.flush().await?;
        position += count as u64;
        stats.sent.fetch_add(count as u64, Ordering::SeqCst);
        if request < config.disconnect_attempts && position - start >= config.disconnect_after {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        if config.bytes_per_second > 0 {
            tokio::time::sleep(Duration::from_secs_f64(
                count as f64 / config.bytes_per_second as f64,
            ))
            .await;
        }
    }
    Ok(())
}

pub fn fill(offset: u64, buffer: &mut [u8], version: u64) {
    for (index, byte) in buffer.iter_mut().enumerate() {
        *byte = crate::test_server::content_byte(offset + index as u64) ^ (version as u8);
    }
}

pub fn checksum(size: u64, version: u64) -> String {
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < size {
        let count = (size - offset).min(buffer.len() as u64) as usize;
        fill(offset, &mut buffer[..count], version);
        digest.update(&buffer[..count]);
        offset += count as u64;
    }
    format!("{:x}", digest.finalize())
}
