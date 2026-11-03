//! Proxy accounts never participate in origin-site credential matching.

use super::*;
use crate::proxy::{ProxyConfig, ProxyLogin, ProxyReference, normalize_endpoint};
use crate::secrets::SecretId;

impl TaskStore {
    pub fn proxy_logins(&self) -> anyhow::Result<Vec<ProxyLogin>> {
        let mut statement = self
            .connection
            .prepare("SELECT id,endpoint,username,revision FROM proxy_logins ORDER BY endpoint")?;
        Ok(statement
            .query_map([], |row| {
                Ok(ProxyLogin {
                    id: row.get(0)?,
                    endpoint: row.get(1)?,
                    username: row.get(2)?,
                    revision: unsigned(row, 3)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    pub fn matching_proxy_login(
        &self,
        config: &ProxyConfig,
    ) -> anyhow::Result<Option<ProxyReference>> {
        let Some(endpoint) = config.endpoint()? else {
            return Ok(None);
        };
        let value: Option<(i64, String, String, u64)> = self
            .connection
            .query_row(
                "SELECT id,username,keychain_key,revision FROM proxy_logins WHERE endpoint=?1",
                [&endpoint],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, unsigned(row, 3)?)),
            )
            .optional()?;
        value
            .map(|(id, username, key, revision)| {
                Ok(ProxyReference {
                    login: ProxyLogin {
                        id,
                        endpoint,
                        username,
                        revision,
                    },
                    key: SecretId::try_from(key)?,
                })
            })
            .transpose()
    }

    pub fn put_proxy_login(
        &mut self,
        endpoint: &str,
        username: &str,
        key: &SecretId,
    ) -> anyhow::Result<ProxyLogin> {
        let endpoint = normalize_endpoint(endpoint)?;
        let transaction = self.connection.unchecked_transaction()?;
        let previous: Option<String> = transaction
            .query_row(
                "SELECT keychain_key FROM proxy_logins WHERE endpoint=?1",
                [&endpoint],
                |row| row.get(0),
            )
            .optional()?;
        let count: u32 =
            transaction.query_row("SELECT count(*) FROM proxy_logins", [], |row| row.get(0))?;
        if previous.is_none() && count >= 1024 {
            bail!("proxy login limit reached");
        }
        self.require_pending_secret(key)?;
        let revision = self.next_login_revision()?;
        if let Some(previous) = previous {
            let previous = SecretId::try_from(previous)?;
            transaction.execute(
                "INSERT OR IGNORE INTO secret_cleanup(key_ref) VALUES(?1)",
                [previous.as_str()],
            )?;
        }
        transaction.execute(
            "INSERT INTO proxy_logins(endpoint,username,keychain_key,revision) VALUES(?1,?2,?3,?4) ON CONFLICT(endpoint) DO UPDATE SET username=excluded.username,keychain_key=excluded.keychain_key,revision=excluded.revision",
            params![endpoint, username, key.as_str(), i64::try_from(revision)?],
        )?;
        transaction.execute(
            "DELETE FROM secret_cleanup WHERE key_ref=?1",
            [key.as_str()],
        )?;
        let id = transaction.query_row(
            "SELECT id FROM proxy_logins WHERE endpoint=?1",
            [&endpoint],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(ProxyLogin {
            id,
            endpoint,
            username: username.into(),
            revision,
        })
    }

    pub fn remove_proxy_login(&mut self, id: i64) -> anyhow::Result<SecretId> {
        let transaction = self.connection.transaction()?;
        let key: String = transaction.query_row(
            "SELECT keychain_key FROM proxy_logins WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        let key = SecretId::try_from(key)?;
        transaction.execute(
            "INSERT OR IGNORE INTO secret_cleanup(key_ref) VALUES(?1)",
            [key.as_str()],
        )?;
        transaction.execute("DELETE FROM proxy_logins WHERE id=?1", [id])?;
        transaction.commit()?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_accounts_migrate_and_remain_separate_from_site_accounts_and_other_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.sqlite3");
        let legacy = Connection::open(&path).unwrap();
        for migration in [
            MIGRATION_1,
            MIGRATION_2,
            MIGRATION_3,
            MIGRATION_4,
            MIGRATION_5,
        ] {
            legacy.execute_batch(migration).unwrap();
        }
        legacy.pragma_update(None, "user_version", 5).unwrap();
        drop(legacy);
        let mut store = TaskStore::open(&path).unwrap();
        let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
        assert_eq!(
            backup
                .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                .unwrap(),
            5
        );
        let site_key = SecretId::random().unwrap();
        let proxy_key = SecretId::random().unwrap();
        store.register_secret(&site_key).unwrap();
        store
            .put_site_login("http://proxy.test:8080/", "site-user", &site_key)
            .unwrap();
        store.register_secret(&proxy_key).unwrap();
        let proxy = store
            .put_proxy_login("http://PROXY.test:8080", "proxy-user", &proxy_key)
            .unwrap();
        assert_eq!(
            store
                .matching_login(&url::Url::parse("http://proxy.test:8080/file").unwrap())
                .unwrap()
                .unwrap()
                .key,
            site_key
        );
        assert_eq!(
            store
                .matching_proxy_login(&ProxyConfig::parse("http://proxy.test:8080").unwrap())
                .unwrap()
                .unwrap()
                .key,
            proxy_key
        );
        for config in [
            ProxyConfig::System,
            ProxyConfig::Direct,
            ProxyConfig::parse("https://proxy.test:8080").unwrap(),
            ProxyConfig::parse("http://proxy.test:8081").unwrap(),
        ] {
            assert!(store.matching_proxy_login(&config).unwrap().is_none());
        }
        let next = SecretId::random().unwrap();
        store.register_secret(&next).unwrap();
        assert_eq!(
            store
                .put_proxy_login(&proxy.endpoint, "new-user", &next)
                .unwrap()
                .id,
            proxy.id
        );
        assert!(store.pending_secret_cleanup().unwrap().contains(&proxy_key));
        assert_eq!(store.remove_proxy_login(proxy.id).unwrap(), next);
        assert!(store.pending_secret_cleanup().unwrap().contains(&next));
        assert!(!store.pending_secret_cleanup().unwrap().contains(&site_key));
    }
}
