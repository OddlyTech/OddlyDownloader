//! Credential boundaries, URL scopes and authenticated request-data storage.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::{Zeroize as _, Zeroizing};

pub const MAX_SECRET_BYTES: usize = 2048;
pub const MAX_HEADERS_BYTES: usize = 32 * 1024;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretText(String);

impl SecretText {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretText {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("invalid credential input")]
    Invalid,
    #[error("system credential store is unavailable")]
    Unavailable,
    #[error("credential is no longer available")]
    Missing,
    #[error("encrypted request data could not be verified")]
    Corrupt,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretId(String);

impl SecretId {
    pub fn random() -> Result<Self, SecretError> {
        let mut random = [0u8; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| SecretError::Unavailable)?;
        Ok(Self(format!(
            "s1-{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SecretId {
    type Error = SecretError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 35
            || !value.starts_with("s1-")
            || !value[3..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(SecretError::Invalid);
        }
        Ok(Self(value))
    }
}

impl From<SecretId> for String {
    fn from(value: SecretId) -> Self {
        value.0
    }
}

/// Implementations must not fall back to plaintext or include platform errors in logs.
/// The controller calls these methods only on bounded blocking workers.
pub trait SecretStore: Send + Sync + 'static {
    fn put(&self, id: &SecretId, value: &[u8]) -> Result<(), SecretError>;
    fn get(&self, id: &SecretId) -> Result<Zeroizing<Vec<u8>>, SecretError>;
    fn delete(&self, id: &SecretId) -> Result<(), SecretError>;
}

pub struct UnavailableSecrets;

impl SecretStore for UnavailableSecrets {
    fn put(&self, _: &SecretId, _: &[u8]) -> Result<(), SecretError> {
        Err(SecretError::Unavailable)
    }
    fn get(&self, _: &SecretId) -> Result<Zeroizing<Vec<u8>>, SecretError> {
        Err(SecretError::Unavailable)
    }
    fn delete(&self, _: &SecretId) -> Result<(), SecretError> {
        Err(SecretError::Unavailable)
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RequestHeaders(pub BTreeMap<String, SecretText>);

impl<'de> Deserialize<'de> for RequestHeaders {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RequestHeaders;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a request header object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut values = BTreeMap::new();
                let mut names = BTreeSet::new();
                while let Some((name, value)) = map.next_entry::<String, SecretText>()? {
                    if !names.insert(name.to_ascii_lowercase()) || values.len() >= 64 {
                        return Err(serde::de::Error::custom(
                            "duplicate or excessive request headers",
                        ));
                    }
                    values.insert(name, value);
                }
                Ok(RequestHeaders(values))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

impl fmt::Debug for RequestHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestHeaders([REDACTED])")
    }
}

impl RequestHeaders {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn validate(&self) -> Result<(), SecretError> {
        let mut names = BTreeSet::new();
        let mut bytes = 0usize;
        if self.0.len() > 64 {
            return Err(SecretError::Invalid);
        }
        for (name, value) in &self.0 {
            let lower = name.to_ascii_lowercase();
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || !names.insert(lower.clone())
                || matches!(
                    lower.as_str(),
                    "host"
                        | "range"
                        | "accept-encoding"
                        | "connection"
                        | "content-length"
                        | "transfer-encoding"
                        | "trailer"
                        | "te"
                        | "upgrade"
                        | "proxy-connection"
                        | "proxy-authorization"
                        | "expect"
                )
                || lower.starts_with("if-")
                || value.expose().len() > 16 * 1024
                || value
                    .expose()
                    .bytes()
                    .any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
            {
                return Err(SecretError::Invalid);
            }
            bytes += name.len() + value.expose().len();
        }
        if bytes > MAX_HEADERS_BYTES {
            return Err(SecretError::Invalid);
        }
        Ok(())
    }
}

/// Unlike string starts_with, this comparison never matches sibling hosts or paths.
pub fn scope_matches(prefix: &str, target: &Url) -> bool {
    let Ok(prefix) = Url::parse(prefix) else {
        return false;
    };
    if origin_key(&prefix).ok() != origin_key(target).ok()
        || origin_key(&prefix).is_err()
        || !safe_path(&prefix)
        || !safe_path(target)
    {
        return false;
    }
    let base = prefix.path();
    target.path() == base
        || (target.path().starts_with(base)
            && (base.ends_with('/') || target.path().as_bytes().get(base.len()) == Some(&b'/')))
}

fn safe_path(url: &Url) -> bool {
    url.path().split('/').all(|segment| {
        let Ok(decoded) = percent_encoding::percent_decode_str(segment).decode_utf8() else {
            return false;
        };
        !matches!(decoded.as_ref(), "." | "..")
            && !decoded
                .chars()
                .any(|c| matches!(c, '/' | '\\' | '%') || c.is_control())
    })
}

pub fn origin_key(url: &Url) -> Result<String, SecretError> {
    let default_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        "ftp" | "ftps" => 21,
        _ => return Err(SecretError::Invalid),
    };
    let host = url.host().ok_or(SecretError::Invalid)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SecretError::Invalid);
    }
    Ok(format!(
        "{}://{}:{}",
        url.scheme(),
        host,
        url.port().unwrap_or(default_port)
    ))
}

pub fn normalize_prefix(value: &str) -> Result<String, SecretError> {
    if value.len() > 8192 {
        return Err(SecretError::Invalid);
    }
    let url = Url::parse(value).map_err(|_| SecretError::Invalid)?;
    origin_key(&url)?;
    if url.query().is_some() || url.fragment().is_some() || !safe_path(&url) {
        return Err(SecretError::Invalid);
    }
    Ok(url.into())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SiteLoginInput {
    pub url_prefix: String,
    pub username: String,
    pub password: SecretText,
}

impl fmt::Debug for SiteLoginInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SiteLoginInput([REDACTED])")
    }
}

impl SiteLoginInput {
    pub fn validate(&self) -> Result<(), SecretError> {
        normalize_prefix(&self.url_prefix)?;
        if self.username.is_empty()
            || self.username.len() > 256
            || self.username.chars().any(|c| c.is_control() || c == ':')
            || self.password.expose().len() > MAX_SECRET_BYTES
            || self.password.expose().chars().any(char::is_control)
        {
            return Err(SecretError::Invalid);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteLogin {
    pub id: i64,
    pub url_prefix: String,
    pub username: String,
    #[serde(default)]
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginVersion {
    pub id: i64,
    pub revision: u64,
}

impl SiteLogin {
    pub fn version(&self) -> LoginVersion {
        LoginVersion {
            id: self.id,
            revision: self.revision,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoginReference {
    pub login: SiteLogin,
    pub key: SecretId,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SealedHeaders {
    pub key: SecretId,
    pub origin: String,
    pub nonce: [u8; 12],
    pub ciphertext: Vec<u8>,
}

impl fmt::Debug for SealedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealedHeaders([ENCRYPTED])")
    }
}

impl SealedHeaders {
    fn aad(&self) -> Vec<u8> {
        format!("od/request/v1\n{}\n{}", self.key.as_str(), self.origin).into_bytes()
    }
}

pub fn seal_headers(
    store: &dyn SecretStore,
    id: SecretId,
    source: &Url,
    headers: &RequestHeaders,
) -> Result<SealedHeaders, SecretError> {
    headers.validate()?;
    let mut key = Zeroizing::new([0u8; 32]);
    let mut nonce = [0u8; 12];
    let rng = SystemRandom::new();
    rng.fill(key.as_mut())
        .map_err(|_| SecretError::Unavailable)?;
    rng.fill(&mut nonce).map_err(|_| SecretError::Unavailable)?;
    let mut sealed = SealedHeaders {
        key: id,
        origin: origin_key(source)?,
        nonce,
        ciphertext: Vec::new(),
    };
    let cipher = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| SecretError::Corrupt)?,
    );
    let mut bytes = Zeroizing::new(serde_json::to_vec(headers).map_err(|_| SecretError::Invalid)?);
    cipher
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(sealed.aad()),
            &mut *bytes,
        )
        .map_err(|_| SecretError::Corrupt)?;
    sealed.ciphertext = bytes.to_vec();
    store.put(&sealed.key, key.as_ref())?;
    Ok(sealed)
}

pub fn open_headers(
    store: &dyn SecretStore,
    sealed: &SealedHeaders,
) -> Result<RequestHeaders, SecretError> {
    if sealed.ciphertext.len() > 256 * 1024 || sealed.origin.len() > 8192 {
        return Err(SecretError::Corrupt);
    }
    let key = store.get(&sealed.key)?;
    let cipher =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).map_err(|_| SecretError::Corrupt)?);
    let mut bytes = Zeroizing::new(sealed.ciphertext.clone());
    let plain = cipher
        .open_in_place(
            Nonce::assume_unique_for_key(sealed.nonce),
            Aad::from(sealed.aad()),
            &mut bytes,
        )
        .map_err(|_| SecretError::Corrupt)?;
    let headers: RequestHeaders =
        serde_json::from_slice(plain).map_err(|_| SecretError::Corrupt)?;
    headers.validate().map_err(|_| SecretError::Corrupt)?;
    Ok(headers)
}

#[derive(Debug)]
pub struct SiteCredentials {
    pub url_prefix: String,
    pub username: String,
    pub password: SecretText,
}

#[derive(Debug, Default)]
pub struct TransferCredentials {
    pub headers: RequestHeaders,
    pub login: Option<SiteCredentials>,
    pub proxy: Option<crate::proxy::ProxyCredentials>,
}

#[derive(Clone)]
pub struct TransferAccess {
    pub store: Arc<dyn SecretStore>,
    pub headers: Option<SealedHeaders>,
    pub login: Option<LoginReference>,
    pub proxy: Option<crate::proxy::ProxyReference>,
}

impl Default for TransferAccess {
    fn default() -> Self {
        Self {
            store: Arc::new(UnavailableSecrets),
            headers: None,
            login: None,
            proxy: None,
        }
    }
}

impl TransferAccess {
    pub async fn load(self) -> Result<TransferCredentials, SecretError> {
        if self.headers.is_none() && self.login.is_none() && self.proxy.is_none() {
            return Ok(TransferCredentials::default());
        }
        tokio::task::spawn_blocking(move || {
            let headers = self
                .headers
                .as_ref()
                .map(|h| open_headers(self.store.as_ref(), h))
                .transpose()?
                .unwrap_or_default();
            let login = self
                .login
                .map(|reference| {
                    let mut bytes = self.store.get(&reference.key)?;
                    let password = std::str::from_utf8(&bytes)
                        .map_err(|_| SecretError::Corrupt)?
                        .to_owned();
                    bytes.zeroize();
                    Ok::<_, SecretError>(SiteCredentials {
                        url_prefix: reference.login.url_prefix,
                        username: reference.login.username,
                        password: SecretText::new(password),
                    })
                })
                .transpose()?;
            let proxy = self
                .proxy
                .map(|reference| {
                    let bytes = self.store.get(&reference.key)?;
                    let password = std::str::from_utf8(&bytes).map_err(|_| SecretError::Corrupt)?;
                    Ok::<_, SecretError>(crate::proxy::ProxyCredentials {
                        endpoint: reference.login.endpoint,
                        username: reference.login.username,
                        password: SecretText::new(password.to_owned()),
                    })
                })
                .transpose()?;
            Ok(TransferCredentials {
                headers,
                login,
                proxy,
            })
        })
        .await
        .map_err(|_| SecretError::Unavailable)?
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct MemorySecrets(pub Mutex<BTreeMap<SecretId, Zeroizing<Vec<u8>>>>);

    impl SecretStore for MemorySecrets {
        fn put(&self, id: &SecretId, value: &[u8]) -> Result<(), SecretError> {
            self.0
                .lock()
                .unwrap()
                .insert(id.clone(), Zeroizing::new(value.to_vec()));
            Ok(())
        }
        fn get(&self, id: &SecretId) -> Result<Zeroizing<Vec<u8>>, SecretError> {
            self.0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(SecretError::Missing)
        }
        fn delete(&self, id: &SecretId) -> Result<(), SecretError> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }

    pub(crate) fn headers() -> RequestHeaders {
        serde_json::from_str(r#"{"Cookie":"session=fixture-secret","X-Api-Key":"fixture-secret"}"#)
            .unwrap()
    }

    #[test]
    fn prefix_matching_observes_origins_path_boundaries_and_encoded_traversal() {
        let prefix = normalize_prefix("https://EXAMPLE.test:443/private").unwrap();
        for good in [
            "https://example.test/private",
            "https://example.test/private/a?token=x",
        ] {
            assert!(scope_matches(&prefix, &Url::parse(good).unwrap()));
        }
        for bad in [
            "https://example.test/private-other",
            "https://example.test.evil/private",
            "http://example.test/private",
            "https://example.test:8443/private",
            "https://example.test/private/%2F../public",
            "https://example.test/private/%252e%252e/public",
            "https://example.test/private/../public",
        ] {
            assert!(!scope_matches(&prefix, &Url::parse(bad).unwrap()), "{bad}");
        }
        for invalid in [
            "https://a:b@example.test/",
            "https://example.test/?token=x",
            "https://example.test/#fragment",
            "file:///tmp",
        ] {
            assert!(normalize_prefix(invalid).is_err());
        }
    }

    #[test]
    fn headers_reject_injection_reserved_fields_duplicates_and_excessive_size() {
        headers().validate().unwrap();
        for input in [
            r#"{"Cookie":"a\r\nAuthorization: x"}"#,
            r#"{"Host":"evil"}"#,
            r#"{"Range":"bytes=0-1"}"#,
            r#"{"if-range":"x"}"#,
            r#"{"proxy-authorization":"x"}"#,
            r#"{"Cookie":"a","cookie":"b"}"#,
            r#"{"bad:name":"a"}"#,
        ] {
            if let Ok(value) = serde_json::from_str::<RequestHeaders>(input) {
                assert!(value.validate().is_err());
            }
        }
        let mut too_large = headers();
        too_large
            .0
            .insert("X-Large".into(), SecretText::new("x".repeat(16 * 1024 + 1)));
        assert!(too_large.validate().is_err());
        assert!(!format!("{:?}", headers()).contains("fixture-secret"));
    }

    #[test]
    fn authenticated_storage_binds_ciphertext_scope_and_key_and_erases_access() {
        let store = MemorySecrets::default();
        let source = Url::parse("https://example.test/private?token=fixture-secret").unwrap();
        let sealed =
            seal_headers(&store, SecretId::random().unwrap(), &source, &headers()).unwrap();
        assert_eq!(open_headers(&store, &sealed).unwrap(), headers());
        assert!(
            !serde_json::to_string(&sealed)
                .unwrap()
                .contains("fixture-secret")
        );
        let mut tampered = sealed.clone();
        tampered.ciphertext[0] ^= 1;
        assert_eq!(
            open_headers(&store, &tampered).unwrap_err(),
            SecretError::Corrupt
        );
        tampered = sealed.clone();
        tampered.origin = "https://other.test:443".into();
        assert_eq!(
            open_headers(&store, &tampered).unwrap_err(),
            SecretError::Corrupt
        );
        store.delete(&sealed.key).unwrap();
        assert_eq!(
            open_headers(&store, &sealed).unwrap_err(),
            SecretError::Missing
        );
    }
}
