//! Native keychain adapter shared by the desktop and headless service.

use od_core::secrets::{SecretError, SecretId, SecretStore};

pub struct SystemSecrets;

fn classify(error: std::io::Error) -> SecretError {
    if error.kind() == std::io::ErrorKind::NotFound {
        SecretError::Missing
    } else {
        SecretError::Unavailable
    }
}

impl SecretStore for SystemSecrets {
    fn put(&self, id: &SecretId, value: &[u8]) -> Result<(), SecretError> {
        od_platform::keychain::put(id.as_str(), value).map_err(classify)
    }

    fn get(&self, id: &SecretId) -> Result<zeroize::Zeroizing<Vec<u8>>, SecretError> {
        od_platform::keychain::get(id.as_str())
            .map(zeroize::Zeroizing::new)
            .map_err(classify)
    }

    fn delete(&self, id: &SecretId) -> Result<(), SecretError> {
        od_platform::keychain::delete(id.as_str()).map_err(classify)
    }
}
