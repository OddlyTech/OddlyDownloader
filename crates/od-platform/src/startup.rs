//! Explicit, per-profile startup registration. Constructing or reading never writes.

use std::io;
use std::path::Path;
#[cfg(any(unix, test))]
use std::path::PathBuf;

use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationState {
    Disabled,
    Enabled,
    Occupied,
}

pub struct StartupRegistration {
    store: Box<dyn Store>,
    content: Vec<u8>,
}

trait Store: Send {
    fn read(&mut self) -> io::Result<Option<Vec<u8>>>;
    fn write(&mut self, content: &[u8]) -> io::Result<()>;
    fn remove(&mut self) -> io::Result<()>;
}

impl StartupRegistration {
    pub fn discover(executable: &Path, data: &Path, settings: &Path) -> io::Result<Self> {
        let entry = Entry::new(executable, data, settings)?;
        #[cfg(windows)]
        {
            let command = entry.windows_command();
            // The documented Run value limit includes the full command line.
            if command.encode_utf16().count() > 260 {
                return Err(invalid());
            }
            Ok(Self {
                store: Box::new(RegistryStore { name: entry.id }),
                content: command.into_bytes(),
            })
        }
        #[cfg(target_os = "macos")]
        {
            let dirs = directories::BaseDirs::new().ok_or_else(invalid)?;
            Ok(Self {
                store: Box::new(FileStore {
                    path: dirs
                        .home_dir()
                        .join("Library/LaunchAgents")
                        .join(format!("{}.plist", entry.id)),
                }),
                content: entry.launch_agent().into_bytes(),
            })
        }
        #[cfg(target_os = "linux")]
        {
            let dirs = directories::BaseDirs::new().ok_or_else(invalid)?;
            Ok(Self {
                store: Box::new(FileStore {
                    path: dirs
                        .config_dir()
                        .join("autostart")
                        .join(format!("{}.desktop", entry.id)),
                }),
                content: entry.desktop_file().into_bytes(),
            })
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = entry;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "startup registration is unsupported",
            ))
        }
    }

    pub fn state(&mut self) -> io::Result<RegistrationState> {
        Ok(match self.store.read()? {
            None => RegistrationState::Disabled,
            Some(content) if content == self.content => RegistrationState::Enabled,
            Some(_) => RegistrationState::Occupied,
        })
    }

    pub fn set(
        &mut self,
        expected: RegistrationState,
        enabled: bool,
    ) -> io::Result<RegistrationState> {
        let current = self.state()?;
        if current != expected || current == RegistrationState::Occupied {
            return Err(conflict());
        }
        match (current, enabled) {
            (RegistrationState::Disabled, true) => self.store.write(&self.content)?,
            (RegistrationState::Enabled, false) => self.store.remove()?,
            _ => {}
        }
        let result = self.state()?;
        let wanted = if enabled {
            RegistrationState::Enabled
        } else {
            RegistrationState::Disabled
        };
        if result != wanted {
            return Err(conflict());
        }
        Ok(result)
    }
}

struct Entry {
    id: String,
    args: Vec<String>,
}

impl Entry {
    fn new(executable: &Path, data: &Path, settings: &Path) -> io::Result<Self> {
        let text = |path: &Path| -> io::Result<String> {
            let value = path.to_str().ok_or_else(invalid)?;
            if !path.is_absolute() || value.chars().any(char::is_control) || value.len() > 4096 {
                return Err(invalid());
            }
            Ok(value.to_owned())
        };
        let executable = text(executable)?;
        let data = text(data)?;
        let settings = text(settings)?;
        let identity = format!("{data}\0{settings}");
        #[cfg(windows)]
        let identity = identity.to_lowercase().replace('/', "\\");
        let hash = Sha256::digest(identity.as_bytes());
        let suffix: String = hash[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            id: format!("com.oddlydownloader.startup.{suffix}"),
            args: vec![
                executable,
                "--data-dir".into(),
                data,
                "--settings-file".into(),
                settings,
                "--silent".into(),
            ],
        })
    }

    #[cfg(any(windows, test))]
    fn windows_command(&self) -> String {
        self.args
            .iter()
            .map(|argument| windows_argument(argument))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[cfg(any(target_os = "macos", test))]
    fn launch_agent(&self) -> String {
        let arguments: String = self
            .args
            .iter()
            .map(|value| format!("    <string>{}</string>\n", xml(value)))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n  <key>Label</key><string>{}</string>\n  <key>ProgramArguments</key><array>\n{arguments}  </array>\n  <key>RunAtLoad</key><true/>\n  <key>LimitLoadToSessionType</key><string>Aqua</string>\n</dict></plist>\n",
            self.id
        )
    }

    #[cfg(any(target_os = "linux", test))]
    fn desktop_file(&self) -> String {
        let arguments = self
            .args
            .iter()
            .map(|argument| desktop_argument(argument))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "[Desktop Entry]\nType=Application\nVersion=1.0\nName=OddlyDownloader\nExec={arguments}\nTerminal=false\nStartupNotify=false\nX-GNOME-Autostart-enabled=true\n"
        )
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "startup paths cannot be represented safely",
    )
}

fn conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "startup registration changed or belongs to another installation",
    )
}

#[cfg(any(windows, test))]
fn windows_argument(argument: &str) -> String {
    let mut result = String::from("\"");
    let mut slashes = 0;
    for character in argument.chars() {
        if character == '\\' {
            slashes += 1;
        } else {
            result.extend(std::iter::repeat_n(
                '\\',
                if character == '"' {
                    slashes * 2 + 1
                } else {
                    slashes
                },
            ));
            result.push(character);
            slashes = 0;
        }
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

#[cfg(any(target_os = "macos", test))]
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "linux", test))]
fn desktop_argument(argument: &str) -> String {
    let mut quoted = String::new();
    for character in argument.chars() {
        if matches!(character, '\\' | '"' | '$' | '`') {
            quoted.push('\\');
        }
        if character == '%' {
            quoted.push('%');
        }
        quoted.push(character);
    }
    format!("\"{}\"", quoted.replace('\\', "\\\\"))
}

#[cfg(any(unix, test))]
struct FileStore {
    path: PathBuf,
}

#[cfg(any(unix, test))]
impl Store for FileStore {
    fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        use std::io::Read as _;
        let metadata = match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_file() || metadata.len() > 64 * 1024 {
            return Ok(Some(Vec::new()));
        }
        let mut content = Vec::new();
        std::fs::File::open(&self.path)?
            .take(64 * 1024 + 1)
            .read_to_end(&mut content)?;
        Ok(Some(content))
    }

    fn write(&mut self, content: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        let parent = self.path.parent().ok_or_else(invalid)?;
        std::fs::create_dir_all(parent)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".oddlydownloader-startup-")
            .tempfile_in(parent)?;
        temporary.write_all(content)?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(&self.path).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                conflict()
            } else {
                error.error
            }
        })?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }

    fn remove(&mut self) -> io::Result<()> {
        std::fs::remove_file(&self.path)?;
        #[cfg(unix)]
        std::fs::File::open(self.path.parent().ok_or_else(invalid)?)?.sync_all()?;
        Ok(())
    }
}

#[cfg(windows)]
struct RegistryStore {
    name: String,
}

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn registry_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((error.code().0 as u32 & 0xffff) as i32)
}

#[cfg(windows)]
impl Store for RegistryStore {
    fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        let value = windows_registry::CURRENT_USER
            .open(RUN_KEY)
            .and_then(|key| key.get_string(&self.name))
            .map_err(registry_error);
        match value {
            Ok(value) => Ok(Some(value.into_bytes())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn write(&mut self, content: &[u8]) -> io::Result<()> {
        let content = std::str::from_utf8(content).map_err(|_| invalid())?;
        windows_registry::CURRENT_USER
            .create(RUN_KEY)
            .and_then(|key| key.set_string(&self.name, content))
            .map_err(registry_error)
    }

    fn remove(&mut self) -> io::Result<()> {
        windows_registry::CURRENT_USER
            .options()
            .write()
            .open(RUN_KEY)
            .and_then(|key| key.remove_value(&self.name))
            .map_err(registry_error)
    }
}

#[cfg(test)]
mod tests;
