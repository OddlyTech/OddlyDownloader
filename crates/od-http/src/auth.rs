//! Bounded HTTP authentication with challenge-scoped, concurrent nonce state.

use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::Engine as _;
use digest_auth::{Algorithm, AlgorithmType, AuthContext, Charset, HttpMethod, Qop};
use od_core::secrets::{SiteCredentials, normalize_prefix, scope_matches};
use reqwest::header::{HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use ring::rand::{SecureRandom as _, SystemRandom};
use url::Url;
use zeroize::Zeroizing;

use crate::TransferError;

const MAX_CHALLENGE_BYTES: usize = 16 * 1024;

pub(crate) struct Authentication {
    credentials: SiteCredentials,
    sessions: Mutex<BTreeMap<String, Session>>,
}

enum Session {
    Basic,
    Digest {
        prompt: digest_auth::WwwAuthenticateHeader,
        cnonce: String,
    },
}

pub(crate) enum Attempt {
    Basic,
    Digest {
        nonce: String,
        realm: String,
        algorithm: Algorithm,
    },
}

pub(crate) struct Signed {
    pub value: HeaderValue,
    pub attempt: Attempt,
}

impl Authentication {
    pub fn new(mut credentials: SiteCredentials) -> Result<Self, TransferError> {
        credentials.url_prefix =
            normalize_prefix(&credentials.url_prefix).map_err(|_| TransferError::Authentication)?;
        let prefix =
            Url::parse(&credentials.url_prefix).map_err(|_| TransferError::Authentication)?;
        if !matches!(prefix.scheme(), "http" | "https")
            || credentials.username.is_empty()
            || credentials.username.len() > 256
            || credentials
                .username
                .chars()
                .any(|c| c.is_control() || c == ':')
            || credentials.password.expose().len() > od_core::secrets::MAX_SECRET_BYTES
            || credentials.password.expose().chars().any(char::is_control)
        {
            return Err(TransferError::Authentication);
        }
        Ok(Self {
            credentials,
            sessions: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn allows(&self, url: &Url) -> bool {
        scope_matches(&self.credentials.url_prefix, url)
    }

    pub fn cached(&self, url: &Url) -> Result<Option<Signed>, TransferError> {
        if !self.allows(url) {
            return Ok(None);
        }
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| TransferError::Authentication)?;
        let Some(session) = sessions.get_mut(url.path()) else {
            return Ok(None);
        };
        let (value, attempt) = match session {
            Session::Basic => {
                let plain = Zeroizing::new(format!(
                    "{}:{}",
                    self.credentials.username,
                    self.credentials.password.expose()
                ));
                let encoded = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD.encode(plain.as_bytes()),
                );
                (
                    Zeroizing::new(format!("Basic {}", encoded.as_str())),
                    Attempt::Basic,
                )
            }
            Session::Digest { prompt, cnonce } => {
                if prompt.nc == u32::MAX {
                    return Err(TransferError::Authentication);
                }
                let uri = Zeroizing::new(match url.query() {
                    Some(query) => format!("{}?{query}", url.path()),
                    None => url.path().to_owned(),
                });
                let mut context = AuthContext::new_with_method(
                    self.credentials.username.as_str(),
                    self.credentials.password.expose(),
                    uri.as_str(),
                    Some(&b""[..]),
                    HttpMethod::GET,
                );
                context.set_custom_cnonce(cnonce.as_str());
                let reply = prompt
                    .respond(&context)
                    .map_err(|_| TransferError::Authentication)?;
                let mut value = Zeroizing::new(reply.to_header_string());
                // Legacy -sess still needs cnonce even when no qop was advertised.
                if prompt.algorithm.sess && prompt.qop.is_none() {
                    value.push_str(&format!(", cnonce=\"{cnonce}\""));
                }
                (
                    value,
                    Attempt::Digest {
                        nonce: prompt.nonce.clone(),
                        realm: prompt.realm.clone(),
                        algorithm: prompt.algorithm,
                    },
                )
            }
        };
        let mut value =
            HeaderValue::from_bytes(value.as_bytes()).map_err(|_| TransferError::Authentication)?;
        value.set_sensitive(true);
        Ok(Some(Signed { value, attempt }))
    }

    pub fn challenge(
        &self,
        url: &Url,
        headers: &HeaderMap,
        previous: Option<&Attempt>,
    ) -> Result<(), TransferError> {
        if !self.allows(url) {
            return Err(TransferError::Authentication);
        }
        let proposed = select_challenge(headers)?;
        if let Some(previous) = previous {
            match (previous, &proposed) {
                (
                    Attempt::Digest {
                        nonce,
                        realm,
                        algorithm,
                    },
                    Session::Digest { prompt, .. },
                ) if prompt.stale
                    && prompt.nonce != *nonce
                    && prompt.realm == *realm
                    && rank(prompt.algorithm) >= rank(*algorithm) => {}
                _ => return Err(TransferError::Authentication),
            }
        }
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| TransferError::Authentication)?;
        if let Some(Session::Digest {
            prompt: current, ..
        }) = sessions.get(url.path())
            && let Session::Digest {
                prompt: proposed, ..
            } = &proposed
            && current.nonce == proposed.nonce
            && current.realm == proposed.realm
            && current.algorithm == proposed.algorithm
            && current.qop == proposed.qop
            && current.userhash == proposed.userhash
            && current.charset == proposed.charset
            && current.opaque == proposed.opaque
        {
            // Simultaneous initial challenges must not reset the shared nonce count.
            return Ok(());
        }
        if !sessions.contains_key(url.path()) && sessions.len() >= 32 {
            return Err(TransferError::Authentication);
        }
        sessions.insert(url.path().to_owned(), proposed);
        Ok(())
    }
}

fn rank(algorithm: Algorithm) -> u8 {
    match algorithm.algo {
        AlgorithmType::MD5 => 1,
        AlgorithmType::SHA2_256 => 2,
        AlgorithmType::SHA2_512_256 => 3,
    }
}

fn select_challenge(headers: &HeaderMap) -> Result<Session, TransferError> {
    let mut parsed = Vec::new();
    let mut size = 0;
    for value in headers.get_all(WWW_AUTHENTICATE) {
        size += value.as_bytes().len();
        if size > MAX_CHALLENGE_BYTES {
            return Err(TransferError::Authentication);
        }
        let value =
            std::str::from_utf8(value.as_bytes()).map_err(|_| TransferError::Authentication)?;
        parsed.extend(parse_challenges(value)?);
        if parsed.len() > 16 {
            return Err(TransferError::Authentication);
        }
    }
    let mut digest = None;
    let mut saw_digest = false;
    let mut basic = false;
    for challenge in parsed {
        if challenge.scheme == "digest" {
            saw_digest = true;
            if let Ok(prompt) = digest_prompt(challenge.parameters)
                && digest
                    .as_ref()
                    .is_none_or(|current: &digest_auth::WwwAuthenticateHeader| {
                        rank(prompt.algorithm) > rank(current.algorithm)
                    })
            {
                digest = Some(prompt);
            }
        } else if challenge.scheme == "basic" {
            basic |= challenge.parameters.contains_key("realm")
                && challenge
                    .parameters
                    .get("charset")
                    .is_none_or(|value| value.eq_ignore_ascii_case("UTF-8"));
        }
    }
    if let Some(prompt) = digest {
        let mut bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| TransferError::Authentication)?;
        return Ok(Session::Digest {
            prompt,
            cnonce: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        });
    }
    if basic && !saw_digest {
        Ok(Session::Basic)
    } else {
        Err(TransferError::Authentication)
    }
}

fn digest_prompt(
    mut parameters: BTreeMap<String, String>,
) -> Result<digest_auth::WwwAuthenticateHeader, TransferError> {
    let mut required = |name| parameters.remove(name).ok_or(TransferError::Authentication);
    let realm = required("realm")?;
    let nonce = required("nonce")?;
    if nonce.is_empty() {
        return Err(TransferError::Authentication);
    }
    let algorithm = match parameters
        .remove("algorithm")
        .unwrap_or_else(|| "MD5".into())
        .to_ascii_lowercase()
        .as_str()
    {
        "md5" => Algorithm::new(AlgorithmType::MD5, false),
        "md5-sess" => Algorithm::new(AlgorithmType::MD5, true),
        "sha-256" => Algorithm::new(AlgorithmType::SHA2_256, false),
        "sha-256-sess" => Algorithm::new(AlgorithmType::SHA2_256, true),
        "sha-512-256" => Algorithm::new(AlgorithmType::SHA2_512_256, false),
        "sha-512-256-sess" => Algorithm::new(AlgorithmType::SHA2_512_256, true),
        _ => return Err(TransferError::Authentication),
    };
    let qop = parameters
        .remove("qop")
        .map(|value| {
            let values: Vec<_> = value.split(',').map(str::trim).collect();
            if values.iter().any(|v| v.eq_ignore_ascii_case("auth")) {
                Ok(vec![Qop::AUTH])
            } else if values.iter().any(|v| v.eq_ignore_ascii_case("auth-int")) {
                Ok(vec![Qop::AUTH_INT])
            } else {
                Err(TransferError::Authentication)
            }
        })
        .transpose()?;
    let charset = match parameters.remove("charset") {
        Some(value) if value.eq_ignore_ascii_case("utf-8") => Charset::UTF8,
        None => Charset::ASCII,
        _ => return Err(TransferError::Authentication),
    };
    let mut flag = |name| match parameters.remove(name).as_deref() {
        Some(value) if value.eq_ignore_ascii_case("true") => Ok(true),
        Some(value) if value.eq_ignore_ascii_case("false") => Ok(false),
        None => Ok(false),
        _ => Err(TransferError::Authentication),
    };
    let stale = flag("stale")?;
    let userhash = flag("userhash")?;
    Ok(digest_auth::WwwAuthenticateHeader {
        realm,
        nonce,
        algorithm,
        qop,
        charset,
        stale,
        userhash,
        opaque: parameters.remove("opaque"),
        domain: None,
        nc: 0,
    })
}

struct Challenge {
    scheme: String,
    parameters: BTreeMap<String, String>,
}

fn token_end(value: &str) -> usize {
    value
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
        .count()
}

fn parse_parameter(value: &str) -> Result<(String, String), TransferError> {
    let end = token_end(value);
    if end == 0 {
        return Err(TransferError::Authentication);
    }
    let name = value[..end].to_ascii_lowercase();
    let value = value[end..]
        .trim_start()
        .strip_prefix('=')
        .ok_or(TransferError::Authentication)?
        .trim();
    let parsed = if let Some(value) = value.strip_prefix('"') {
        let mut output = Vec::new();
        let mut escaped = false;
        let mut closed = false;
        for (index, byte) in value.bytes().enumerate() {
            if escaped {
                output.push(byte);
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                if !value[index + 1..].trim().is_empty() {
                    return Err(TransferError::Authentication);
                }
                closed = true;
                break;
            } else {
                output.push(byte);
            }
        }
        if !closed {
            return Err(TransferError::Authentication);
        }
        String::from_utf8(output).map_err(|_| TransferError::Authentication)?
    } else {
        if value.is_empty() || token_end(value) != value.len() {
            return Err(TransferError::Authentication);
        }
        value.to_owned()
    };
    Ok((name, parsed))
}

fn parse_challenges(value: &str) -> Result<Vec<Challenge>, TransferError> {
    if value.len() > MAX_CHALLENGE_BYTES
        || value.bytes().any(|b| (b < 32 && b != b'\t') || b == 127)
    {
        return Err(TransferError::Authentication);
    }
    let mut pieces = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (index, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == b',' && !quoted {
            pieces.push(&value[start..index]);
            start = index + 1;
        }
    }
    if quoted || escaped {
        return Err(TransferError::Authentication);
    }
    pieces.push(&value[start..]);
    let mut output: Vec<Challenge> = Vec::new();
    for piece in pieces {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let end = token_end(piece);
        if end == 0 {
            return Err(TransferError::Authentication);
        }
        let rest = piece[end..].trim_start();
        let parameter = if rest.starts_with('=') {
            piece
        } else {
            if end < piece.len() && !piece.as_bytes()[end].is_ascii_whitespace() {
                return Err(TransferError::Authentication);
            }
            output.push(Challenge {
                scheme: piece[..end].to_ascii_lowercase(),
                parameters: BTreeMap::new(),
            });
            if output.len() > 16 {
                return Err(TransferError::Authentication);
            }
            rest
        };
        let current = output.last_mut().ok_or(TransferError::Authentication)?;
        if !parameter.is_empty() && matches!(current.scheme.as_str(), "basic" | "digest") {
            let (name, value) = parse_parameter(parameter)?;
            if current.parameters.len() >= 32 || current.parameters.insert(name, value).is_some() {
                return Err(TransferError::Authentication);
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests;
