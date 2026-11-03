//! Versioned settings and portable application paths.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const fn version() -> u32 {
    1
}
const fn parallel() -> usize {
    3
}
const fn retries() -> u32 {
    5
}
fn locale() -> String {
    "zh-CN".to_owned()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "version")]
    pub version: u32,
    #[serde(default = "locale")]
    pub locale: String,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub download_dir: Option<PathBuf>,
    #[serde(default = "parallel")]
    pub max_parallel: usize,
    #[serde(default)]
    pub connections: Option<usize>,
    #[serde(default = "retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub allocation: crate::model::Allocation,
    #[serde(default)]
    pub proxy: crate::proxy::ProxyConfig,
    #[serde(default)]
    pub name_conflict: crate::creation::NameConflictDefault,
    #[serde(default)]
    pub notifications: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: version(),
            locale: locale(),
            theme: Theme::default(),
            download_dir: None,
            max_parallel: parallel(),
            connections: None,
            max_retries: retries(),
            allocation: crate::model::Allocation::default(),
            proxy: crate::proxy::ProxyConfig::default(),
            name_conflict: crate::creation::NameConflictDefault::default(),
            notifications: false,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> anyhow::Result<()> {
        self.proxy.validate()?;
        if self.version != version() {
            bail!("unsupported settings version");
        }
        if !["zh-CN", "en-US", "zh-TW", "ja-JP"].contains(&self.locale.as_str()) {
            bail!("unsupported locale");
        }
        if !(1..=32).contains(&self.max_parallel)
            || self
                .connections
                .is_some_and(|count| !(1..=32).contains(&count))
            || self.max_retries > 20
        {
            bail!("invalid download limits");
        }
        if let Some(directory) = &self.download_dir {
            crate::model::path_text(directory)?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("opening settings"),
        };
        let mut bytes = Vec::new();
        file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SETTINGS_BYTES {
            bail!("settings file exceeds the size limit");
        }
        let settings: Self = serde_json::from_slice(&bytes).context("invalid settings JSON")?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".od-settings-")
            .tempfile_in(parent)?;
        serde_json::to_writer_pretty(&mut temporary, self)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary.persist(path).map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub settings_file: PathBuf,
}

impl AppPaths {
    pub fn discover() -> anyhow::Result<Self> {
        let project = directories::ProjectDirs::from("com", "oddlydownloader", "OddlyDownloader")
            .context("cannot locate application directories")?;
        Ok(Self {
            data_dir: project.data_dir().to_owned(),
            settings_file: project.config_dir().join("settings.json"),
        })
    }

    /// Keeps tests and portable profiles entirely inside an explicit directory.
    pub fn in_directory(path: &Path) -> anyhow::Result<Self> {
        crate::model::path_text(path)?;
        let directory = std::path::absolute(path)?;
        Ok(Self {
            settings_file: directory.join("settings.json"),
            data_dir: directory,
        })
    }

    pub fn database(&self) -> PathBuf {
        self.data_dir.join("oddlydownloader.sqlite3")
    }

    pub fn default_download_dir(&self, settings: &Settings) -> anyhow::Result<PathBuf> {
        if let Some(path) = &settings.download_dir {
            return Ok(std::path::absolute(path)?);
        }
        directories::UserDirs::new()
            .and_then(|dirs| dirs.download_dir().map(Path::to_owned))
            .ok_or_else(|| anyhow::anyhow!("set an explicit download directory"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_configuration_loads_and_atomic_replacement_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"locale":"en-US"}"#).unwrap();
        let mut settings = Settings::load(&path).unwrap();
        assert_eq!(settings.max_parallel, 3);
        assert_eq!(settings.connections, None);
        assert_eq!(settings.theme, Theme::System);
        assert_eq!(
            settings.name_conflict,
            crate::creation::NameConflictDefault::Ask
        );
        assert_eq!(settings.allocation, crate::model::Allocation::Sparse);
        assert_eq!(settings.proxy, crate::proxy::ProxyConfig::System);
        assert!(!settings.notifications);
        settings.notifications = true;
        settings.theme = Theme::Dark;
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), settings);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn invalid_or_future_settings_are_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        for original in [r#"{"version":999}"#, r#"{"max_parallel":0}"#, "{bad"] {
            std::fs::write(&path, original).unwrap();
            assert!(Settings::load(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        assert_eq!(
            Settings::load(&directory.path().join("missing")).unwrap(),
            Settings::default()
        );
    }
}
