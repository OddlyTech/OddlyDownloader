use super::*;
use crate::proxy::ProxyLoginInput;
use crate::secrets::{LoginVersion, SecretText, SiteLoginInput, tests::MemorySecrets};

fn put(proxy: bool, password: &str, expected: Option<Option<LoginVersion>>) -> Command {
    if proxy {
        let login = ProxyLoginInput {
            endpoint: "http://proxy.test:8080".into(),
            username: "fixture-user".into(),
            password: SecretText::new(password.into()),
        };
        match expected {
            Some(expected) => Command::PutProxyLoginIfUnchanged { login, expected },
            None => Command::PutProxyLogin { login },
        }
    } else {
        let login = SiteLoginInput {
            url_prefix: "https://example.test/private/".into(),
            username: "fixture-user".into(),
            password: SecretText::new(password.into()),
        };
        match expected {
            Some(expected) => Command::PutSiteLoginIfUnchanged { login, expected },
            None => Command::PutSiteLogin { login },
        }
    }
}

fn version(response: Response) -> LoginVersion {
    match response {
        Response::SiteLogin { login } => login.version(),
        Response::ProxyLogin { login } => login.version(),
        _ => panic!("expected account metadata"),
    }
}

fn remove(proxy: bool, expected: LoginVersion) -> Command {
    if proxy {
        Command::RemoveProxyLoginIfUnchanged { expected }
    } else {
        Command::RemoveSiteLoginIfUnchanged { expected }
    }
}

#[tokio::test]
async fn account_versions_protect_against_password_only_changes_and_deleted_id_reuse() {
    for proxy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::in_directory(directory.path()).unwrap();
        let (driver, _) = fixture();
        let vault = Arc::new(MemorySecrets::default());
        let engine =
            Engine::with_secret_store(paths.clone(), driver.clone(), vault.clone()).unwrap();
        let first = version(
            engine
                .handle
                .execute(put(proxy, "first-synthetic-secret", Some(None)))
                .await
                .unwrap(),
        );
        let duplicate = put(proxy, "duplicate-synthetic-secret", Some(None));
        assert!(!format!("{duplicate:?}").contains("duplicate-synthetic-secret"));
        assert_eq!(
            engine.handle.execute(duplicate).await.unwrap_err(),
            CommandError::Conflict
        );
        let second = version(
            engine
                .handle
                .execute(put(proxy, "second-synthetic-secret", None))
                .await
                .unwrap(),
        );
        assert_eq!(first.id, second.id);
        assert!(second.revision > first.revision);
        assert_eq!(
            engine
                .handle
                .execute(put(proxy, "stale-synthetic-secret", Some(Some(first))))
                .await
                .unwrap_err(),
            CommandError::Conflict
        );
        assert_eq!(
            engine
                .handle
                .execute(remove(proxy, first))
                .await
                .unwrap_err(),
            CommandError::Conflict
        );
        let third = version(
            engine
                .handle
                .execute(put(proxy, "third-synthetic-secret", Some(Some(second))))
                .await
                .unwrap(),
        );
        engine.handle.execute(remove(proxy, third)).await.unwrap();
        let recreated = version(
            engine
                .handle
                .execute(put(proxy, "recreated-synthetic-secret", Some(None)))
                .await
                .unwrap(),
        );
        assert_eq!(third.id, recreated.id);
        assert!(recreated.revision > third.revision);
        assert_eq!(
            engine
                .handle
                .execute(remove(proxy, third))
                .await
                .unwrap_err(),
            CommandError::Conflict
        );
        assert_eq!(
            engine
                .handle
                .execute(put(proxy, "stale-synthetic-secret", Some(Some(third))))
                .await
                .unwrap_err(),
            CommandError::Conflict
        );
        stop(engine).await;
        {
            let store = TaskStore::open(&paths.database()).unwrap();
            let (stored, key) = if proxy {
                let reference = store
                    .matching_proxy_login(
                        &crate::proxy::ProxyConfig::parse("http://proxy.test:8080").unwrap(),
                    )
                    .unwrap()
                    .unwrap();
                (reference.login.version(), reference.key)
            } else {
                let reference = store
                    .matching_login(&url::Url::parse("https://example.test/private/file").unwrap())
                    .unwrap()
                    .unwrap();
                (reference.login.version(), reference.key)
            };
            assert_eq!(stored, recreated);
            assert_eq!(
                vault.0.lock().unwrap().get(&key).unwrap().as_slice(),
                b"recreated-synthetic-secret"
            );
            assert!(
                !String::from_utf8_lossy(&std::fs::read(paths.database()).unwrap())
                    .contains("synthetic-secret")
            );
        }
        let engine = Engine::with_secret_store(paths, driver, vault).unwrap();
        let restored = version(
            engine
                .handle
                .execute(put(
                    proxy,
                    "after-restart-synthetic-secret",
                    Some(Some(recreated)),
                ))
                .await
                .unwrap(),
        );
        assert!(restored.revision > recreated.revision);
        engine
            .handle
            .execute(remove(proxy, restored))
            .await
            .unwrap();
        stop(engine).await;
    }
}
