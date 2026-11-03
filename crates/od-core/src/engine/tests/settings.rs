use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditional_settings_save_rejects_stale_edits_and_persists_a_matching_update() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let (driver, _) = fixture();
    let engine = Engine::spawn(paths.clone(), driver.clone()).unwrap();
    let old = Settings::default();
    let newer = Settings {
        max_parallel: 7,
        ..old.clone()
    };
    // Existing clients can continue to use the original command encoding.
    let legacy = serde_json::json!({"type": "update_settings", "settings": newer});
    let command = serde_json::from_value::<Command>(legacy).unwrap();
    engine.handle.execute(command).await.unwrap();
    let edited = Settings {
        theme: crate::settings::Theme::Dark,
        ..old.clone()
    };
    assert_eq!(
        engine
            .handle
            .execute(Command::UpdateSettingsIfUnchanged {
                settings: edited.clone(),
                expected: Box::new(old),
            })
            .await
            .unwrap_err(),
        CommandError::Conflict
    );
    assert_eq!(Settings::load(&paths.settings_file).unwrap(), newer);
    let merged = Settings {
        max_parallel: newer.max_parallel,
        ..edited
    };
    engine
        .handle
        .execute(Command::UpdateSettingsIfUnchanged {
            settings: merged.clone(),
            expected: Box::new(newer),
        })
        .await
        .unwrap();
    stop(engine).await;
    let engine = Engine::spawn(paths, driver).unwrap();
    let Response::Settings { settings } =
        engine.handle.execute(Command::GetSettings).await.unwrap()
    else {
        panic!("expected settings")
    };
    assert_eq!(settings, merged);
    stop(engine).await;
}
