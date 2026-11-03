//! Independent fixture verification; never used by the transfer client.

use super::*;
use base64::Engine as _;
use md5::Digest as _;
use od_core::secrets::SecretText;

const NONCE: &str = "fixture-nonce";
const NEXT_NONCE: &str = "fixture-next-nonce";

#[derive(Debug, Clone)]
pub enum AuthScheme {
    Basic,
    Digest {
        algorithm: String,
        qop: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub scheme: AuthScheme,
    pub username: String,
    pub password: SecretText,
    pub stale_once: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            scheme: AuthScheme::Basic,
            username: "fixture-user".into(),
            password: SecretText::new("fixture-password".into()),
            stale_once: false,
        }
    }
}

impl AuthConfig {
    fn challenge(&self, stats: &ServerStats, stale: bool) -> String {
        match &self.scheme {
            AuthScheme::Basic => "Basic realm=\"fixture\", charset=\"UTF-8\"".into(),
            AuthScheme::Digest { algorithm, qop } => {
                let nonce = if stats.nonce_expired.load(Ordering::SeqCst) {
                    NEXT_NONCE
                } else {
                    NONCE
                };
                let mut value = format!(
                    "Digest realm=\"fixture\", nonce=\"{nonce}\", algorithm={algorithm}, opaque=\"fixture-opaque\", charset=UTF-8"
                );
                if let Some(qop) = qop {
                    value.push_str(&format!(", qop=\"{qop}\""));
                }
                if stale {
                    value.push_str(", stale=true");
                }
                value
            }
        }
    }

    pub(super) fn authorize(&self, request: &Request, stats: &ServerStats) -> Result<(), String> {
        let reject = || self.challenge(stats, false);
        let value = request
            .headers
            .get("authorization")
            .filter(|v| !v.is_empty())
            .ok_or_else(reject)?;
        match &self.scheme {
            AuthScheme::Basic => {
                let expected = format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(format!(
                        "{}:{}",
                        self.username,
                        self.password.expose()
                    ))
                );
                if *value != expected {
                    stats.rejected_credentials.fetch_add(1, Ordering::SeqCst);
                    return Err(reject());
                }
            }
            AuthScheme::Digest { algorithm, qop } => {
                // The fixture uses the dependency parser; the client does not.
                let signed =
                    digest_auth::AuthorizationHeader::parse(value).map_err(|_| reject())?;
                let hash = |bytes: &[u8]| match algorithm.trim_end_matches("-sess") {
                    "MD5" => format!("{:x}", md5::Md5::digest(bytes)),
                    "SHA-256" => format!("{:x}", sha2::Sha256::digest(bytes)),
                    "SHA-512-256" => format!("{:x}", sha2::Sha512_256::digest(bytes)),
                    _ => panic!("unsupported fixture algorithm"),
                };
                let cnonce = signed.cnonce.as_deref().unwrap_or("");
                let selected_qop = qop.as_ref().map(|values| {
                    if values.split(',').any(|v| v.trim() == "auth") {
                        "auth"
                    } else {
                        "auth-int"
                    }
                });
                let mut ha1 = hash(
                    format!("{}:fixture:{}", self.username, self.password.expose()).as_bytes(),
                );
                if algorithm.ends_with("-sess") {
                    ha1 = hash(format!("{ha1}:{}:{cnonce}", signed.nonce).as_bytes());
                }
                let ha2 = hash(
                    match selected_qop {
                        Some("auth-int") => format!("GET:{}:{}", request.target, hash(b"")),
                        _ => format!("GET:{}", request.target),
                    }
                    .as_bytes(),
                );
                let expected = hash(
                    match selected_qop {
                        Some(qop) => format!(
                            "{ha1}:{}:{:08x}:{cnonce}:{qop}:{ha2}",
                            signed.nonce, signed.nc
                        ),
                        None => format!("{ha1}:{}:{ha2}", signed.nonce),
                    }
                    .as_bytes(),
                );
                if signed.username != self.username
                    || signed.realm != "fixture"
                    || signed.uri != request.target
                    || signed.algorithm.to_string() != *algorithm
                    || signed.qop.map(|v| v.to_string()).as_deref() != selected_qop
                    || signed.opaque.as_deref() != Some("fixture-opaque")
                    || signed.response != expected
                    || ![NONCE, NEXT_NONCE].contains(&signed.nonce.as_str())
                {
                    stats.rejected_credentials.fetch_add(1, Ordering::SeqCst);
                    return Err(reject());
                }
                if self.stale_once && signed.nonce == NONCE {
                    stats.nonce_expired.store(true, Ordering::SeqCst);
                    return Err(self.challenge(stats, true));
                }
                if selected_qop.is_some()
                    && (signed.nc == 0
                        || cnonce.is_empty()
                        || !stats
                            .nonce_counts
                            .lock()
                            .unwrap()
                            .insert((format!("{}:{cnonce}", signed.nonce), signed.nc)))
                {
                    stats.rejected_credentials.fetch_add(1, Ordering::SeqCst);
                    return Err(reject());
                }
            }
        }
        stats.authenticated_requests.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
