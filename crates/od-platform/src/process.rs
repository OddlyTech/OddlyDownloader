//! Launch a background service without retaining its caller's standard streams.

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// The executable is selected explicitly; no shell or command expansion is used.
pub fn spawn_background(executable: &Path, arguments: &[OsString]) -> io::Result<()> {
    #[cfg(windows)]
    return windows::spawn(executable, arguments);

    #[cfg(not(windows))]
    {
        use std::process::{Command, Stdio};
        let mut child = Command::new(executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Reap when hosted by a long-lived frontend; short-lived clients may exit first.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt as _;

    use ::windows::Win32::Foundation::CloseHandle;
    use ::windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };
    use ::windows::core::{PCWSTR, PWSTR};

    pub(super) fn spawn(executable: &Path, arguments: &[OsString]) -> io::Result<()> {
        let application = terminated(executable.as_os_str())?;
        let mut command = Vec::new();
        quote(&mut command, executable.as_os_str())?;
        for argument in arguments {
            command.push(b' ' as u16);
            quote(&mut command, argument)?;
        }
        command.push(0);
        if command.len() > 32_767 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "command is too long",
            ));
        }
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: all pointers reference live, correctly sized buffers. No handles,
        // including pipes inherited by this process, may reach the new service.
        unsafe {
            CreateProcessW(
                PCWSTR(application.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &startup,
                &mut process,
            )
        }
        .map_err(io::Error::from)?;
        // SAFETY: CreateProcessW succeeded and transferred ownership of both handles.
        unsafe {
            let _ = CloseHandle(process.hThread);
            let _ = CloseHandle(process.hProcess);
        }
        Ok(())
    }

    fn terminated(value: &OsStr) -> io::Result<Vec<u16>> {
        let mut units: Vec<_> = value.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "argument contains NUL",
            ));
        }
        units.push(0);
        Ok(units)
    }

    fn quote(output: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
        let units = terminated(value)?;
        output.push(b'"' as u16);
        let mut slashes = 0;
        for &unit in &units[..units.len() - 1] {
            if unit == b'\\' as u16 {
                slashes += 1;
                continue;
            }
            let escaping = if unit == b'"' as u16 { slashes + 1 } else { 0 };
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes + escaping));
            output.push(unit);
            slashes = 0;
        }
        output.extend(std::iter::repeat_n(b'\\' as u16, 2 * slashes));
        output.push(b'"' as u16);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn quotes_preserve_spaces_quotes_and_trailing_backslashes() {
            for (input, expected) in [
                ("", "\"\""),
                ("a b", "\"a b\""),
                ("a\"b", "\"a\\\"b\""),
                ("path\\", "\"path\\\\\""),
                ("a\\\"b", "\"a\\\\\\\"b\""),
            ] {
                let mut output = Vec::new();
                quote(&mut output, OsStr::new(input)).unwrap();
                assert_eq!(String::from_utf16(&output).unwrap(), expected);
            }
            assert!(terminated(OsStr::new("bad\0value")).is_err());
        }
    }
}
