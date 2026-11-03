use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

use super::Endpoint;

pub enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(stream) => Pin::new(stream).poll_read(cx, buffer),
            Self::Client(stream) => Pin::new(stream).poll_read(cx, buffer),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Server(stream) => Pin::new(stream).poll_write(cx, data),
            Self::Client(stream) => Pin::new(stream).poll_write(cx, data),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(stream) => Pin::new(stream).poll_flush(cx),
            Self::Client(stream) => Pin::new(stream).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Client(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

pub struct Listener {
    next: NamedPipeServer,
    name: String,
    sddl: Vec<u16>,
}

impl Listener {
    pub async fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        let sddl = current_user_descriptor()?;
        let next = create_pipe(&endpoint.name, &sddl, true)?;
        Ok(Self {
            next,
            name: endpoint.name.clone(),
            sddl,
        })
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        self.next.connect().await?;
        let next = create_pipe(&self.name, &self.sddl, false)?;
        Ok(Stream::Server(std::mem::replace(&mut self.next, next)))
    }
}

pub async fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    // Tokio defaults to SECURITY_IDENTIFICATION, never impersonation.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match ClientOptions::new().open(&endpoint.name) {
            Ok(stream) => return Ok(Stream::Client(stream)),
            Err(error) if error.raw_os_error() == Some(231) => {
                // An existing listener may be replacing its connected instance.
                // Retry only acquisition, before any command has been transmitted.
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "engine pipe remained busy",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

struct LocalMemory(*mut core::ffi::c_void);
impl Drop for LocalMemory {
    fn drop(&mut self) {
        // SAFETY: these allocations were returned by the Windows LocalAlloc APIs.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0)));
        }
    }
}

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the handle returned by OpenProcessToken.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn current_user_descriptor() -> io::Result<Vec<u16>> {
    let mut token = HANDLE::default();
    // SAFETY: the output handle points to initialized storage; only token metadata is queried.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(io::Error::from)?;
    let token = Token(token);
    let mut length = 0;
    // SAFETY: the empty query obtains the required buffer size without dereferencing data.
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut length);
    }
    if length < size_of::<TOKEN_USER>() as u32 || length > 64 * 1024 {
        return Err(io::Error::other("could not determine the current user"));
    }
    let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the buffer is sufficiently large and aligned for TOKEN_USER and stays alive below.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            length,
            &mut length,
        )
    }
    .map_err(io::Error::from)?;
    // SAFETY: a successful query initialized the aligned TOKEN_USER buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = PWSTR::null();
    // SAFETY: the SID points into the live token buffer; Windows allocates the output string.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) }.map_err(io::Error::from)?;
    let _memory = LocalMemory(sid.0.cast());
    // SAFETY: ConvertSidToStringSidW returned a nul-terminated UTF-16 string.
    let sid =
        unsafe { sid.to_string() }.map_err(|_| io::Error::other("invalid user identifier"))?;
    Ok(format!("D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain(Some(0))
        .collect())
}

fn create_pipe(name: &str, sddl: &[u16], first: bool) -> io::Result<NamedPipeServer> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sddl is nul-terminated and the output pointer remains valid until freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut descriptor,
            None,
        )
    }
    .map_err(io::Error::from)?;
    let _memory = LocalMemory(descriptor.0);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: Windows copies the security descriptor during CreateNamedPipeW.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}
