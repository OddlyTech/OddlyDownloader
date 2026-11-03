//! IDM-compatible launch arguments shared by console and desktop frontends.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;

use crate::model::validate_source;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct IdmInvocation {
    pub source: Option<String>,
    pub directory: Option<PathBuf>,
    pub file_name: Option<String>,
    pub silent: bool,
    pub queued: bool,
    pub start_queue: bool,
}

impl fmt::Debug for IdmInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdmInvocation")
            .field("source", &self.source.as_deref().map(crate::redact_source))
            .field("directory", &self.directory)
            .field("file_name", &self.file_name)
            .field("silent", &self.silent)
            .field("queued", &self.queued)
            .field("start_queue", &self.start_queue)
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum IdmError {
    #[error("unsupported IDM option; supported switches are /d, /p, /f, /n, /a and /s")]
    UnknownOption,
    #[error("IDM option is missing a value")]
    MissingValue,
    #[error("IDM option was supplied more than once")]
    DuplicateOption,
    #[error("IDM options require /d URL or /s; /p, /f and /a also require /d")]
    MissingAction,
    #[error("invalid IDM download source or filename")]
    InvalidValue,
}

fn switch(argument: &OsStr) -> Option<u8> {
    let bytes = argument.to_str()?.as_bytes();
    if bytes.len() != 2 || bytes[0] != b'/' {
        return None;
    }
    let option = bytes[1].to_ascii_lowercase();
    b"dpfnas".contains(&option).then_some(option)
}

pub fn is_idm_switch(argument: &OsStr) -> bool {
    switch(argument).is_some()
}

/// Receives OS-tokenized arguments, without the executable or frontend options.
pub fn parse_idm(arguments: &[OsString]) -> Result<IdmInvocation, IdmError> {
    let mut result = IdmInvocation::default();
    let mut seen = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let option = switch(argument).ok_or(IdmError::UnknownOption)?;
        if seen.contains(&option) {
            return Err(IdmError::DuplicateOption);
        }
        seen.push(option);
        if matches!(option, b'd' | b'p' | b'f') {
            let value = arguments.next().ok_or(IdmError::MissingValue)?;
            if value.is_empty() || is_idm_switch(value) {
                return Err(IdmError::MissingValue);
            }
            match option {
                b'd' => {
                    let source = value.to_str().ok_or(IdmError::InvalidValue)?;
                    validate_source(source).map_err(|_| IdmError::InvalidValue)?;
                    result.source = Some(source.into());
                }
                b'p' => result.directory = Some(value.into()),
                b'f' => {
                    result.file_name = Some(value.to_str().ok_or(IdmError::InvalidValue)?.into())
                }
                _ => unreachable!(),
            }
        } else {
            match option {
                b'n' => result.silent = true,
                b'a' => result.queued = true,
                b's' => result.start_queue = true,
                _ => unreachable!(),
            }
        }
    }
    if result.source.is_none()
        && (!result.start_queue
            || result.directory.is_some()
            || result.file_name.is_some()
            || result.queued)
    {
        return Err(IdmError::MissingAction);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<IdmInvocation, IdmError> {
        parse_idm(&arguments.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn accepts_download_queue_silent_and_unicode_paths_without_resplitting() {
        let result = parse(&[
            "/D",
            "https://example.test/file?token=secret",
            "/p",
            "downloads/\u{8D44}\u{6599} files",
            "/f",
            "a b.zip",
            "/n",
            "/a",
            "/s",
        ])
        .unwrap();
        assert!(result.silent && result.queued && result.start_queue);
        assert_eq!(result.file_name.as_deref(), Some("a b.zip"));
        assert_eq!(
            result.directory,
            Some("downloads/\u{8D44}\u{6599} files".into())
        );
        assert!(!format!("{result:?}").contains("secret"));
        assert_eq!(
            parse(&["/s"]).unwrap(),
            IdmInvocation {
                start_queue: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn rejects_ambiguous_duplicate_and_incomplete_invocations_without_echoing_input() {
        for arguments in [
            vec![],
            vec!["/n"],
            vec!["/a"],
            vec!["/p", "directory", "/s"],
            vec!["/d"],
            vec!["/d", "/a"],
            vec!["/s", "/S"],
            vec!["/d", "https://example.test/", "/x"],
            vec!["/d", "https://user:private@example.test/"],
        ] {
            let error = parse(&arguments).unwrap_err();
            assert!(!error.to_string().contains("private"));
        }
        assert!(!is_idm_switch(OsStr::new("/downloads/file")));
    }
}
