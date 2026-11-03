//! Platform adapter and bounded input. Secrets are never accepted as command arguments.

use anyhow::bail;
use od_core::protocol::Command;
use od_core::secrets::{RequestHeaders, SecretText, SiteLoginInput};
use od_core::settings::AppPaths;
use std::io::{IsTerminal as _, Read as _};
use std::path::PathBuf;

#[derive(Debug, Default, clap::Args)]
pub struct HeaderInput {
    /// Read a JSON object of request headers from a file.
    #[arg(long, conflicts_with = "headers_stdin")]
    pub headers_file: Option<PathBuf>,
    /// Read request header JSON from standard input.
    #[arg(long)]
    pub headers_stdin: bool,
}

impl HeaderInput {
    pub fn read(&self) -> anyhow::Result<RequestHeaders> {
        if self.headers_file.is_none() && !self.headers_stdin {
            return Ok(RequestHeaders::default());
        }
        let bytes = read_input(self.headers_file.as_deref(), 256 * 1024)?;
        let headers: RequestHeaders = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid request header JSON"))?;
        headers.validate()?;
        Ok(headers)
    }
}

#[derive(Debug, clap::Args)]
pub struct HeadersArgs {
    pub id: i64,
    #[command(flatten)]
    pub input: HeaderInput,
    /// Remove saved request headers from an inactive task.
    #[arg(long, conflicts_with_all = ["headers_file", "headers_stdin"])]
    pub clear: bool,
}

#[derive(clap::Subcommand)]
pub enum LoginCommand {
    /// List site scopes and usernames; never return passwords.
    List,
    /// Add or replace a site login. Password input is not echoed or logged.
    Set {
        url_prefix: String,
        username: String,
        #[arg(long, conflicts_with = "password_stdin")]
        password_file: Option<PathBuf>,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Remove the login and its app-owned system credential.
    Remove { id: i64 },
}

impl std::fmt::Debug for LoginCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::List => f.write_str("LoginCommand::List"),
            Self::Remove { id } => f.debug_tuple("LoginCommand::Remove").field(id).finish(),
            Self::Set { .. } => f.write_str("LoginCommand::Set([REDACTED])"),
        }
    }
}

fn read_input(
    path: Option<&std::path::Path>,
    max: usize,
) -> anyhow::Result<zeroize::Zeroizing<Vec<u8>>> {
    let reader: Box<dyn std::io::Read> = match path {
        Some(path) => Box::new(
            std::fs::File::open(path)
                .map_err(|_| anyhow::anyhow!("cannot open secret input file"))?,
        ),
        None => {
            if std::io::stdin().is_terminal() {
                bail!("pipe secret input or use an explicit input file");
            }
            Box::new(std::io::stdin())
        }
    };
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("cannot read secret input"))?;
    if bytes.len() > max {
        bail!("secret input exceeds size limit");
    }
    Ok(bytes)
}

fn password_input(bytes: &[u8]) -> anyhow::Result<SecretText> {
    let bytes = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes);
    if bytes.len() > od_core::secrets::MAX_SECRET_BYTES {
        bail!("credential exceeds size limit");
    }
    let value = std::str::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("credential input must be UTF-8"))?;
    if value.chars().any(char::is_control) {
        bail!("invalid credential input");
    }
    Ok(SecretText::new(value.to_owned()))
}

pub async fn login(
    paths: &AppPaths,
    command: LoginCommand,
    auto_start: bool,
) -> anyhow::Result<()> {
    let command = match command {
        LoginCommand::List => Command::ListSiteLogins,
        LoginCommand::Remove { id } => Command::RemoveSiteLogin { id },
        LoginCommand::Set {
            url_prefix,
            username,
            password_file,
            password_stdin,
        } => {
            if password_file.is_none() && !password_stdin {
                bail!("provide --password-stdin or --password-file");
            }
            let bytes = read_input(
                password_file.as_deref(),
                od_core::secrets::MAX_SECRET_BYTES + 2,
            )?;
            let login = SiteLoginInput {
                url_prefix,
                username,
                password: password_input(&bytes)?,
            };
            login.validate()?;
            Command::PutSiteLogin { login }
        }
    };
    crate::managed::send(paths, command, auto_start).await
}

pub async fn headers(paths: &AppPaths, args: HeadersArgs, auto_start: bool) -> anyhow::Result<()> {
    if !args.clear && args.input.headers_file.is_none() && !args.input.headers_stdin {
        bail!("provide --headers-stdin, --headers-file or --clear");
    }
    let headers = args.input.read()?;
    crate::managed::send(
        paths,
        Command::SetRequestHeaders {
            id: args.id,
            headers,
        },
        auto_start,
    )
    .await
}

#[derive(clap::Subcommand)]
pub enum ProxyLoginCommand {
    /// List saved proxy endpoints and usernames, never passwords.
    List,
    /// Save an account for exactly this proxy endpoint.
    Set {
        endpoint: String,
        username: String,
        #[arg(long, conflicts_with = "password_stdin")]
        password_file: Option<PathBuf>,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Remove the saved proxy account and its app-owned credential.
    Remove { id: i64 },
}

impl std::fmt::Debug for ProxyLoginCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyLoginCommand([REDACTED])")
    }
}

pub async fn proxy_login(
    paths: &AppPaths,
    command: ProxyLoginCommand,
    auto_start: bool,
) -> anyhow::Result<()> {
    let command = match command {
        ProxyLoginCommand::List => Command::ListProxyLogins,
        ProxyLoginCommand::Remove { id } => Command::RemoveProxyLogin { id },
        ProxyLoginCommand::Set {
            endpoint,
            username,
            password_file,
            password_stdin,
        } => {
            if password_file.is_none() && !password_stdin {
                bail!("provide --password-stdin or --password-file");
            }
            let bytes = read_input(
                password_file.as_deref(),
                od_core::secrets::MAX_SECRET_BYTES + 2,
            )?;
            let login = od_core::proxy::ProxyLoginInput {
                endpoint,
                username,
                password: password_input(&bytes)?,
            };
            login.validate()?;
            Command::PutProxyLogin { login }
        }
    };
    crate::managed::send(paths, command, auto_start).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_pipe_only_removes_one_terminal_newline_and_errors_do_not_echo_input() {
        assert_eq!(
            password_input(b" fixture-password \r\n").unwrap().expose(),
            " fixture-password "
        );
        assert!(password_input(b"first\nfixture-password\n").is_err());
        assert!(
            !password_input(b"first\nfixture-password\n")
                .unwrap_err()
                .to_string()
                .contains("fixture-password")
        );
    }
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod integration_tests;
