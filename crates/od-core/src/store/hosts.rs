use super::*;
use crate::hosts::{HostProfile, MAX_HOST_PROFILES};

impl TaskStore {
    pub fn host_profiles(&self) -> anyhow::Result<Vec<HostProfile>> {
        let mut query = self.connection.prepare(
            "SELECT host,best_connections,cap_connections,cap_until,ranges_supported,updated_at
             FROM host_profiles ORDER BY updated_at DESC,host LIMIT ?1",
        )?;
        let profiles = query
            .query_map([MAX_HOST_PROFILES as i64], |row| {
                Ok(HostProfile {
                    host: row.get(0)?,
                    best_connections: row.get::<_, u32>(1)? as usize,
                    cap_connections: row.get::<_, Option<u32>>(2)?.map(|value| value as usize),
                    cap_until: row.get(3)?,
                    ranges_supported: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for profile in &profiles {
            profile.validate()?;
        }
        Ok(profiles)
    }

    pub fn save_host_profiles(&mut self, profiles: &[HostProfile]) -> anyhow::Result<()> {
        if profiles.len() > MAX_HOST_PROFILES {
            bail!("too many host observations");
        }
        for profile in profiles {
            profile.validate()?;
        }
        let transaction = self.connection.transaction()?;
        {
            let mut update = transaction.prepare_cached(
                "INSERT INTO host_profiles(host,best_connections,cap_connections,cap_until,ranges_supported,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(host) DO UPDATE SET
                 best_connections=excluded.best_connections, cap_connections=excluded.cap_connections,
                 cap_until=excluded.cap_until, ranges_supported=excluded.ranges_supported, updated_at=excluded.updated_at
                 WHERE excluded.updated_at >= host_profiles.updated_at",
            )?;
            for profile in profiles {
                update.execute(params![
                    profile.host,
                    profile.best_connections as i64,
                    profile.cap_connections.map(|value| value as i64),
                    profile.cap_until,
                    profile.ranges_supported,
                    profile.updated_at
                ])?;
            }
        }
        transaction.execute(
            "DELETE FROM host_profiles WHERE host NOT IN (
            SELECT host FROM host_profiles ORDER BY updated_at DESC,host LIMIT ?1)",
            [MAX_HOST_PROFILES as i64],
        )?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_survive_reopen_and_reject_invalid_or_stale_updates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        let mut store = TaskStore::open(&path).unwrap();
        let mut profile = HostProfile::new("example.test".into());
        profile.best_connections = 8;
        profile.cap_connections = Some(2);
        profile.cap_until = Some(600_000);
        profile.ranges_supported = Some(true);
        profile.updated_at = 123;
        store.save_host_profiles(&[profile.clone()]).unwrap();
        let mut older = profile.clone();
        older.updated_at -= 1;
        older.best_connections = 4;
        store.save_host_profiles(&[older]).unwrap();
        let mut invalid = profile.clone();
        invalid.host = "example.test?token=private".into();
        assert!(store.save_host_profiles(&[invalid]).is_err());
        drop(store);
        let store = TaskStore::open(&path).unwrap();
        assert_eq!(store.host_profiles().unwrap(), vec![profile]);
    }

    #[test]
    fn cache_keeps_only_the_most_recent_hosts() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&directory.path().join("tasks.sqlite3")).unwrap();
        let profiles: Vec<_> = (0..MAX_HOST_PROFILES)
            .map(|index| {
                let mut profile = HostProfile::new(format!("host-{index}.test"));
                profile.updated_at = index as i64;
                profile
            })
            .collect();
        store.save_host_profiles(&profiles).unwrap();
        let mut newest = HostProfile::new("newest.test".into());
        newest.updated_at = 10_000;
        store.save_host_profiles(&[newest]).unwrap();
        let saved = store.host_profiles().unwrap();
        assert_eq!(saved.len(), MAX_HOST_PROFILES);
        assert_eq!(saved[0].host, "newest.test");
        assert!(!saved.iter().any(|profile| profile.host == "host-0.test"));
    }
}
