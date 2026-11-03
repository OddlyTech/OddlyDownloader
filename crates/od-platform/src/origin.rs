//! Mark completed downloads without changing global security policy.

use std::io;
use std::path::Path;

use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkOutcome {
    Applied,
    Unsupported,
}

fn public_origin(source: &Url) -> io::Result<String> {
    if !matches!(source.scheme(), "http" | "https" | "ftp" | "ftps") || source.host_str().is_none()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid download origin",
        ));
    }
    let mut origin = source.clone();
    origin
        .set_username("")
        .map_err(|_| io::Error::other("invalid download origin"))?;
    origin
        .set_password(None)
        .map_err(|_| io::Error::other("invalid download origin"))?;
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    Ok(origin.into())
}

/// Call before publication, then sync and rename the same partial file.
/// Only the origin is stored: signed paths, query strings and credentials are omitted.
pub fn mark_download(path: &Path, source: &Url) -> io::Result<MarkOutcome> {
    let origin = public_origin(source)?;
    write_mark(path, &origin)
}

#[cfg(windows)]
fn write_mark(path: &Path, origin: &str) -> io::Result<MarkOutcome> {
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    // Prevent replacement while the named alternate stream is being opened.
    let _rename_guard = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(3)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let file = crate::disk::open_partial(path, false)?;
    let mut stream_path = path.as_os_str().to_owned();
    stream_path.push(":Zone.Identifier");
    let mut stream = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(stream_path)?;
    write!(stream, "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={origin}\r\n")?;
    stream.sync_all()?;
    file.sync_all()?;
    Ok(MarkOutcome::Applied)
}

#[cfg(target_os = "linux")]
fn write_mark(path: &Path, origin: &str) -> io::Result<MarkOutcome> {
    use std::os::fd::AsRawFd as _;
    let file = crate::disk::open_partial(path, false)?;
    // SAFETY: the open descriptor, NUL-terminated key and byte slice stay valid.
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"user.xdg.origin.url".as_ptr(),
            origin.as_ptr().cast(),
            origin.len(),
            0,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
            return Ok(MarkOutcome::Unsupported);
        }
        return Err(error);
    }
    file.sync_all()?;
    Ok(MarkOutcome::Applied)
}

#[cfg(target_os = "macos")]
fn write_mark(path: &Path, _origin: &str) -> io::Result<MarkOutcome> {
    use std::os::fd::AsRawFd as _;
    use std::time::{SystemTime, UNIX_EPOCH};
    let file = crate::disk::open_partial(path, false)?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let value = format!("0081;{seconds:x};OddlyDownloader;");
    // SAFETY: the descriptor and buffers remain valid; the macOS ABI includes position and flags.
    if unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    file.sync_all()?;
    Ok(MarkOutcome::Applied)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn write_mark(_path: &Path, _origin: &str) -> io::Result<MarkOutcome> {
    Ok(MarkOutcome::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_omits_credentials_signed_paths_queries_and_fragments() {
        let source =
            Url::parse("https://alice:password@example.test:8443/private/file?token=secret#key")
                .unwrap();
        assert_eq!(
            public_origin(&source).unwrap(),
            "https://example.test:8443/"
        );
        assert_eq!(
            public_origin(&Url::parse("ftps://[::1]:2121/file").unwrap()).unwrap(),
            "ftps://[::1]:2121/"
        );
        assert!(public_origin(&Url::parse("file:///private").unwrap()).is_err());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn hardlinked_files_are_not_marked() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("original");
        std::fs::write(&path, b"keep").unwrap();
        std::fs::hard_link(&path, directory.path().join("alias")).unwrap();
        let error =
            mark_download(&path, &Url::parse("https://example.test/").unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(path).unwrap(), b"keep");
    }

    #[cfg(windows)]
    #[test]
    fn mark_survives_rename_and_never_changes_the_payload() {
        let directory = tempfile::tempdir().unwrap();
        let part = directory.path().join("file.odpart");
        let destination = directory.path().join("file.bin");
        std::fs::write(&part, b"payload").unwrap();
        let source = Url::parse("https://example.test/private?token=secret").unwrap();
        assert_eq!(mark_download(&part, &source).unwrap(), MarkOutcome::Applied);
        std::fs::rename(&part, &destination).unwrap();
        mark_download(&destination, &source).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
        let mut stream = destination.into_os_string();
        stream.push(":Zone.Identifier");
        assert_eq!(
            std::fs::read_to_string(stream).unwrap(),
            "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.test/\r\n"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn extended_attribute_survives_rename_without_changing_the_payload() {
        use std::os::fd::AsRawFd as _;
        let directory = tempfile::tempdir().unwrap();
        let part = directory.path().join("file.odpart");
        let destination = directory.path().join("file.bin");
        std::fs::write(&part, b"payload").unwrap();
        let source = Url::parse("https://example.test/private?token=secret").unwrap();
        let marked = mark_download(&part, &source).unwrap();
        #[cfg(target_os = "linux")]
        if marked == MarkOutcome::Unsupported {
            return;
        }
        assert_eq!(marked, MarkOutcome::Applied);
        std::fs::rename(&part, &destination).unwrap();
        let file = std::fs::File::open(&destination).unwrap();
        let mut value = [0u8; 512];
        #[cfg(target_os = "linux")]
        // SAFETY: the descriptor, terminated attribute name and output buffer are valid.
        let count = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                c"user.xdg.origin.url".as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        #[cfg(target_os = "macos")]
        // SAFETY: macOS adds the position and option arguments to the same buffer contract.
        let count = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                c"com.apple.quarantine".as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        assert!(count > 0);
        let value = std::str::from_utf8(&value[..count as usize]).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(value, "https://example.test/");
        #[cfg(target_os = "macos")]
        assert!(value.starts_with("0081;") && value.ends_with(";OddlyDownloader;"));
        assert_eq!(std::fs::read(destination).unwrap(), b"payload");
    }
}
