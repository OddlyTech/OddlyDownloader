//! Space checks and allocation without changing system or filesystem settings.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Keep room for checkpoints, metadata and unrelated filesystem activity.
pub const SPACE_RESERVE: u64 = 100 * 1024 * 1024;

pub fn ensure_capacity(available: u64, remaining: u64) -> io::Result<()> {
    if remaining
        .checked_add(SPACE_RESERVE)
        .is_none_or(|required| available < required)
    {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient disk space",
        ));
    }
    Ok(())
}

pub fn check_space(directory: &Path, remaining: u64) -> io::Result<()> {
    ensure_capacity(available_space(directory)?, remaining)
}

/// Validate an existing partial file before any truncation or positional writes.
pub fn open_partial(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() || !is_private_regular_file(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "partial file must not be a link or directory",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn is_private_regular_file(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(file.metadata()?.nlink() == 1)
}

#[cfg(windows)]
fn is_private_regular_file(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the open handle stays valid and the API initializes the output structure.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(io::Error::from)?;
    Ok(info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
}

pub fn allocate(file: &File, length: u64, full: bool) -> io::Result<()> {
    if length > i64::MAX as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file length is too large",
        ));
    }
    if full && length > 0 {
        allocate_full(file, length)?;
    } else {
        mark_sparse(file)?;
    }
    file.set_len(length)
}

#[cfg(windows)]
pub fn available_space(directory: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;

    let mut path: Vec<_> = directory.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory contains NUL",
        ));
    }
    path.push(0);
    let mut available = 0;
    // SAFETY: the path is nul terminated; Windows initializes the output value.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut available), None, None) }
        .map_err(io::Error::from)?;
    Ok(available)
}

#[cfg(unix)]
pub fn available_space(directory: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(directory.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "directory contains NUL"))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: statvfs writes a complete structure on success and the path stays alive.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs succeeded.
    let stats = unsafe { stats.assume_init() };
    Ok((stats.f_bavail as u128)
        .saturating_mul(stats.f_frsize as u128)
        .min(u64::MAX as u128) as u64)
}

#[cfg(windows)]
fn allocate_full(file: &File, length: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
    };

    let info = FILE_ALLOCATION_INFO {
        AllocationSize: length as i64,
    };
    // SAFETY: the handle and fixed-sized allocation structure remain valid for the call.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileAllocationInfo,
            (&info as *const FILE_ALLOCATION_INFO).cast(),
            size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    }
    .map_err(io::Error::from)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn allocate_full(file: &File, length: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor remains open; the checked length fits the supported 64-bit offset.
    let result = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, length as libc::off_t) };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn allocate_full(file: &File, length: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATECONTIG,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: length as libc::off_t,
        fst_bytesalloc: 0,
    };
    // SAFETY: F_PREALLOCATE receives the required initialized fstore_t on an open descriptor.
    let contiguous = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
    if contiguous != 0 {
        store.fst_flags = libc::F_ALLOCATEALL;
        // SAFETY: the same valid structure requests allocation without a contiguity requirement.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn mark_sparse(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0;
    // SAFETY: FSCTL_SET_SPARSE requires no buffers and the file handle remains open.
    let result = unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )
    };
    match result {
        Ok(()) => Ok(()),
        // FAT and other filesystems may not support sparse allocation; set_len remains valid.
        Err(error)
            if matches!(
                io::Error::from(error.clone()).raw_os_error(),
                Some(1 | 50 | 87)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(io::Error::from(error)),
    }
}

#[cfg(not(windows))]
fn mark_sparse(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_and_overflow_are_checked_before_allocation() {
        assert!(ensure_capacity(SPACE_RESERVE + 10, 10).is_ok());
        assert!(ensure_capacity(SPACE_RESERVE + 9, 10).is_err());
        assert!(ensure_capacity(u64::MAX, u64::MAX).is_err());
    }

    #[test]
    fn sparse_and_full_allocation_create_the_requested_length() {
        let directory = tempfile::tempdir().unwrap();
        assert!(available_space(directory.path()).unwrap() > 0);
        for full in [false, true] {
            let file = tempfile::tempfile_in(directory.path()).unwrap();
            check_space(directory.path(), 1024 * 1024).unwrap();
            allocate(&file, 1024 * 1024, full).unwrap();
            assert_eq!(file.metadata().unwrap().len(), 1024 * 1024);
        }
    }
}
