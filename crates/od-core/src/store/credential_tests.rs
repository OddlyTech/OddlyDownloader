use super::*;
use crate::proxy::ProxyLogin;
use crate::secrets::{SecretId, SiteLogin};

#[test]
fn version_eleven_accounts_migrate_with_persistent_versions_and_old_metadata_still_loads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("old.sqlite3");
    let legacy = Connection::open(&path).unwrap();
    for migration in [
        MIGRATION_1,
        MIGRATION_2,
        MIGRATION_3,
        MIGRATION_4,
        MIGRATION_5,
        MIGRATION_6,
        MIGRATION_7,
        MIGRATION_8,
        MIGRATION_9,
        MIGRATION_10,
        MIGRATION_11,
    ] {
        legacy.execute_batch(migration).unwrap();
    }
    let old = SecretId::random().unwrap();
    legacy.execute("INSERT INTO site_logins(url_prefix,username,keychain_key) VALUES('https://example.test/','user',?1)", [old.as_str()]).unwrap();
    legacy.execute("INSERT INTO proxy_logins(endpoint,username,keychain_key) VALUES('http://proxy.test/','user',?1)", [old.as_str()]).unwrap();
    legacy.pragma_update(None, "user_version", 11).unwrap();
    drop(legacy);
    let mut store = TaskStore::open(&path).unwrap();
    assert_eq!(store.site_logins().unwrap()[0].revision, 1);
    assert_eq!(store.proxy_logins().unwrap()[0].revision, 1);
    let backup = Connection::open(store.migration_backup().unwrap()).unwrap();
    assert_eq!(
        backup
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        11
    );
    let fresh = SecretId::random().unwrap();
    store.register_secret(&fresh).unwrap();
    let changed = store
        .put_site_login("https://example.test/", "user", &fresh)
        .unwrap();
    assert!(changed.revision > 1);
    drop(store);
    let mut store = TaskStore::open(&path).unwrap();
    let fresh = SecretId::random().unwrap();
    store.register_secret(&fresh).unwrap();
    let proxy = store
        .put_proxy_login("http://proxy.test", "user", &fresh)
        .unwrap();
    assert!(proxy.revision > changed.revision);
    assert_eq!(
        serde_json::from_str::<SiteLogin>(
            r#"{"id":1,"url_prefix":"https://example.test/","username":"user"}"#
        )
        .unwrap()
        .revision,
        0
    );
    assert_eq!(
        serde_json::from_str::<ProxyLogin>(
            r#"{"id":1,"endpoint":"http://proxy.test/","username":"user"}"#
        )
        .unwrap()
        .revision,
        0
    );
}
