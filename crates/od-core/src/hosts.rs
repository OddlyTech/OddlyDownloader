//! Bounded, non-secret performance hints persisted by the controller.

use serde::{Deserialize, Serialize};
use url::Url;

pub const MAX_HOST_PROFILES: usize = 1024;
pub const HOST_COOLDOWN_MS: i64 = 600_000;

const fn initial_connections() -> usize {
    4
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProfile {
    pub host: String,
    #[serde(default = "initial_connections")]
    pub best_connections: usize,
    #[serde(default)]
    pub cap_connections: Option<usize>,
    #[serde(default)]
    pub cap_until: Option<i64>,
    #[serde(default)]
    pub ranges_supported: Option<bool>,
    #[serde(default)]
    pub updated_at: i64,
}

impl HostProfile {
    pub fn new(host: String) -> Self {
        Self {
            host,
            best_connections: initial_connections(),
            cap_connections: None,
            cap_until: None,
            ranges_supported: None,
            updated_at: 0,
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let valid_host = Url::parse(&format!("http://{}/", self.host))
            .ok()
            .is_some_and(|url| host_key(&url).as_deref() == Some(self.host.as_str()));
        if !valid_host
            || self.host.len() > 253
            || !(1..=32).contains(&self.best_connections)
            || self
                .cap_connections
                .is_some_and(|count| !(1..=32).contains(&count))
            || self.cap_connections.is_some() != self.cap_until.is_some()
            || self.cap_until.is_some_and(|until| until < 0)
            || self.updated_at < 0
        {
            anyhow::bail!("invalid host performance profile");
        }
        Ok(())
    }

    pub fn active_cap(&self, now: i64) -> Option<(usize, i64)> {
        self.cap_connections
            .zip(self.cap_until)
            .filter(|(_, until)| *until > now)
    }

    pub fn initial_connections(&self, now: i64) -> usize {
        self.active_cap(now)
            .map_or(self.best_connections, |(cap, _)| {
                self.best_connections.min(cap)
            })
    }
}

pub fn host_key(url: &Url) -> Option<String> {
    url.host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_profiles_have_defaults_and_expired_caps_do_not_limit_connections() {
        let mut profile: HostProfile = serde_json::from_str(r#"{"host":"example.test"}"#).unwrap();
        profile.validate().unwrap();
        assert_eq!(profile, HostProfile::new("example.test".into()));
        profile.best_connections = 8;
        profile.cap_connections = Some(2);
        profile.cap_until = Some(600_000);
        assert_eq!(profile.initial_connections(599_999), 2);
        assert_eq!(profile.initial_connections(600_000), 8);
    }

    #[test]
    fn keys_are_hostnames_and_never_paths_queries_or_credentials() {
        let source =
            Url::parse("https://alice:synthetic@EXAMPLE.test.:8443/path?token=private").unwrap();
        assert_eq!(host_key(&source).as_deref(), Some("example.test"));
        for bad in [
            "",
            "example.test/path",
            "alice@example.test",
            "example.test?token=secret",
            "EXAMPLE.test",
            "example.test:8080",
        ] {
            assert!(HostProfile::new(bad.into()).validate().is_err());
        }
        HostProfile::new("[::1]".into()).validate().unwrap();
    }
}
