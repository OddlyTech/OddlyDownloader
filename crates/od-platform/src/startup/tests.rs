use super::*;
use std::sync::{Arc, Mutex};

#[test]
fn a_file_created_after_the_state_read_is_not_overwritten() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("owned.desktop");
    let mut store = FileStore { path: path.clone() };
    assert_eq!(store.read().unwrap(), None);
    std::fs::write(&path, b"another installation").unwrap();
    assert_eq!(
        store.write(b"ours").unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"another installation");
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 1);
}

#[test]
fn registration_is_read_only_by_default_and_keeps_unrelated_files() {
    let temporary = tempfile::tempdir().unwrap();
    let parent = temporary.path().join("autostart");
    let path = parent.join("owned.desktop");
    let mut registration = StartupRegistration {
        store: Box::new(FileStore { path: path.clone() }),
        content: b"planned registration".to_vec(),
    };
    assert_eq!(registration.state().unwrap(), RegistrationState::Disabled);
    assert_eq!(
        registration
            .set(RegistrationState::Disabled, false)
            .unwrap(),
        RegistrationState::Disabled
    );
    assert!(!parent.exists());
    registration.set(RegistrationState::Disabled, true).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"planned registration");
    let other = parent.join("other.desktop");
    std::fs::write(&other, b"other application").unwrap();
    assert!(
        registration
            .set(RegistrationState::Disabled, false)
            .is_err()
    );
    registration.set(RegistrationState::Enabled, false).unwrap();
    assert!(!path.exists());
    assert_eq!(std::fs::read(&other).unwrap(), b"other application");
    assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
}

#[test]
fn foreign_changed_or_nonregular_registrations_are_not_overwritten() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("owned.plist");
    let mut registration = StartupRegistration {
        store: Box::new(FileStore { path: path.clone() }),
        content: b"ours".to_vec(),
    };
    std::fs::write(&path, b"manually edited").unwrap();
    assert_eq!(registration.state().unwrap(), RegistrationState::Occupied);
    for expected in [
        RegistrationState::Disabled,
        RegistrationState::Enabled,
        RegistrationState::Occupied,
    ] {
        for enabled in [false, true] {
            assert_eq!(
                registration.set(expected, enabled).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"manually edited");
        }
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(registration.state().unwrap(), RegistrationState::Occupied);
    assert!(registration.set(RegistrationState::Disabled, true).is_err());
    std::fs::remove_dir(&path).unwrap();
    #[cfg(unix)]
    {
        let unrelated = temporary.path().join("other");
        std::fs::write(&unrelated, b"unrelated").unwrap();
        std::os::unix::fs::symlink(&unrelated, &path).unwrap();
        assert_eq!(registration.state().unwrap(), RegistrationState::Occupied);
        assert!(
            registration
                .set(RegistrationState::Occupied, false)
                .is_err()
        );
        assert_eq!(std::fs::read(unrelated).unwrap(), b"unrelated");
    }
}

#[test]
fn command_serialization_quotes_metacharacters_for_each_native_format() {
    assert_eq!(
        windows_argument(r#"C:\space path\file.exe"#),
        r#""C:\space path\file.exe""#
    );
    assert_eq!(windows_argument("a\"b\\"), "\"a\\\"b\\\\\"");
    assert_eq!(
        desktop_argument(r#"a "b" $c `d` \e %f"#),
        r#""a \\"b\\" \\$c \\`d\\` \\\\e %%f""#
    );
    let entry = Entry {
        id: "com.oddlydownloader.startup.test".into(),
        args: vec![
            "/apps/怪下载 & tools/app".into(),
            "</string><key>RunAtLoad</key>".into(),
            "--silent".into(),
        ],
    };
    let plist = entry.launch_agent();
    assert!(plist.contains("<string>/apps/怪下载 &amp; tools/app</string>"));
    assert!(plist.contains("&lt;/string&gt;&lt;key&gt;RunAtLoad&lt;/key&gt;"));
    assert_eq!(plist.matches("<key>RunAtLoad</key>").count(), 1);
    let desktop = entry.desktop_file();
    assert_eq!(
        desktop
            .lines()
            .filter(|line| line.starts_with("Exec="))
            .count(),
        1
    );
    assert!(desktop.contains("Terminal=false"));
    assert!(desktop.contains("--silent"));
    assert!(entry.windows_command().starts_with('"'));
}

#[test]
fn profile_identity_is_stable_and_arguments_reject_injected_lines() {
    let temporary = tempfile::tempdir().unwrap();
    let data = temporary.path().join("profile 资料");
    let settings = data.join("settings.json");
    let executable = temporary.path().join("oddlydownloader.exe");
    let first = Entry::new(&executable, &data, &settings).unwrap();
    let moved = Entry::new(&temporary.path().join("moved.exe"), &data, &settings).unwrap();
    assert_eq!(first.id, moved.id);
    assert_ne!(first.windows_command(), moved.windows_command());
    assert_eq!(
        first.args,
        [
            executable.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--settings-file",
            settings.to_str().unwrap(),
            "--silent"
        ]
    );
    assert_ne!(
        first.id,
        Entry::new(&executable, &data.join("other"), &settings)
            .unwrap()
            .id
    );
    assert!(Entry::new(Path::new("relative.exe"), &data, &settings).is_err());
    assert!(Entry::new(&executable, &data.join("bad\nExec=attack"), &settings).is_err());
}

#[derive(Default)]
struct StoredEntry {
    content: Option<Vec<u8>>,
    writes: usize,
    deny: bool,
}

struct MemoryStore(Arc<Mutex<StoredEntry>>);
impl Store for MemoryStore {
    fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().content.clone())
    }
    fn write(&mut self, content: &[u8]) -> io::Result<()> {
        let mut value = self.0.lock().unwrap();
        value.writes += 1;
        if value.deny {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "fixture denied",
            ));
        }
        value.content = Some(content.to_vec());
        Ok(())
    }
    fn remove(&mut self) -> io::Result<()> {
        let mut value = self.0.lock().unwrap();
        value.writes += 1;
        value.content = None;
        Ok(())
    }
}

#[test]
fn registry_replacement_uses_compare_before_write_and_reports_write_failure() {
    let state = Arc::new(Mutex::new(StoredEntry::default()));
    let mut registration = StartupRegistration {
        store: Box::new(MemoryStore(state.clone())),
        content: b"quoted command".to_vec(),
    };
    assert_eq!(registration.state().unwrap(), RegistrationState::Disabled);
    assert_eq!(state.lock().unwrap().writes, 0);
    state.lock().unwrap().content = Some(b"another install".to_vec());
    assert!(registration.set(RegistrationState::Disabled, true).is_err());
    assert_eq!(state.lock().unwrap().writes, 0);
    *state.lock().unwrap() = StoredEntry {
        deny: true,
        ..Default::default()
    };
    assert_eq!(
        registration
            .set(RegistrationState::Disabled, true)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(registration.state().unwrap(), RegistrationState::Disabled);
    assert_eq!(state.lock().unwrap().writes, 1);
}
