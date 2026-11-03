//! Small app-owned binary secrets in the system keychain; no plaintext fallback.

use keyring_core::api::CredentialStoreApi as _;
use std::io;

const SERVICE: &str = "com.oddlydownloader.credentials.v1";

fn entry(id: &str) -> io::Result<keyring_core::Entry> {
    if id.len() != 35
        || !id.starts_with("s1-")
        || !id[3..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid credential reference",
        ));
    }
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new().map_err(classify)?;
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new().map_err(classify)?;
    #[cfg(target_os = "linux")]
    let store = dbus_secret_service_keyring_store::Store::new().map_err(classify)?;
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    return store.build(SERVICE, id, None).map_err(classify);
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "system credential store is unavailable",
    ))
}

fn classify(error: keyring_core::Error) -> io::Error {
    let kind = if matches!(error, keyring_core::Error::NoEntry) {
        io::ErrorKind::NotFound
    } else {
        io::ErrorKind::PermissionDenied
    };
    io::Error::new(kind, "system credential operation failed")
}

pub fn put(id: &str, secret: &[u8]) -> io::Result<()> {
    if secret.len() > 2048 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "credential exceeds size limit",
        ));
    }
    entry(id)?.set_secret(secret).map_err(classify)
}

pub fn get(id: &str) -> io::Result<Vec<u8>> {
    entry(id)?.get_secret().map_err(classify)
}

pub fn delete(id: &str) -> io::Result<()> {
    match entry(id)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(classify(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_references_never_reach_the_system_store() {
        for id in ["", "other-app", "s1-1234", "s1-../../credentials"] {
            assert_eq!(
                put(id, b"synthetic").unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(get(id).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(delete(id).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }
}
