//! Bounded native messaging framing and the isolated P0 probe protocol.
//! This is not the P4 capture relay or an IPC server.

use std::io::{Read, Write};

use serde::Deserialize;
use serde_json::{Value, json};

pub const HOST_NAME: &str = "com.oddlydownloader.p0_probe";
pub const MAX_INBOUND: u32 = 16 * 1024 * 1024;
pub const MAX_OUTBOUND: u32 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("native message I/O failed")]
    Io(#[from] std::io::Error),
    #[error("native message exceeds the configured size limit or is empty")]
    Size,
}

/// A clean EOF before a new header is normal; truncated frames are errors.
pub fn read_frame(input: &mut impl Read, limit: u32) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0_u8; 4];
    match input.read_exact(&mut header[..1]) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    input.read_exact(&mut header[1..])?;
    let length = u32::from_ne_bytes(header);
    if length == 0 || length > limit {
        return Err(FrameError::Size);
    }
    let mut body = vec![0_u8; length as usize];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

pub fn write_frame(output: &mut impl Write, body: &[u8], limit: u32) -> Result<(), FrameError> {
    let length = u32::try_from(body.len()).map_err(|_| FrameError::Size)?;
    if length == 0 || length > limit {
        return Err(FrameError::Size);
    }
    output.write_all(&length.to_ne_bytes())?;
    output.write_all(body)?;
    output.flush()?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Hello {
        v: u16,
        id: String,
    },
    Ping {
        v: u16,
        id: String,
    },
    Probe {
        v: u16,
        id: String,
        #[serde(default)]
        payload: String,
        #[serde(default)]
        reply_bytes: u32,
    },
    LaunchProbe {
        v: u16,
        id: String,
    },
}

impl Request {
    fn header(&self) -> (u16, &str) {
        match self {
            Self::Hello { v, id }
            | Self::Ping { v, id }
            | Self::Probe { v, id, .. }
            | Self::LaunchProbe { v, id } => (*v, id),
        }
    }
}

fn error(id: Option<&str>, code: &str) -> Value {
    json!({ "v": od_core::PROTOCOL_VERSION, "type": "error", "id": id, "code": code })
}

/// No incoming payload, parse error or browser argument is copied to logs.
pub fn dispatch(body: &[u8], launch: &mut impl FnMut() -> bool) -> Value {
    let Ok(request) = serde_json::from_slice::<Request>(body) else {
        return error(None, "invalid_message");
    };
    let (version, id) = request.header();
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return error(None, "invalid_id");
    }
    if version != od_core::PROTOCOL_VERSION {
        return error(Some(id), "unsupported_version");
    }
    let mut response = json!({ "v": od_core::PROTOCOL_VERSION, "id": id, "type": "pong", "host_pid": std::process::id() });
    match request {
        Request::Hello { .. } => {
            response["type"] = "hello".into();
            response["host"] = HOST_NAME.into();
            response["max_inbound"] = MAX_INBOUND.into();
            response["max_outbound"] = MAX_OUTBOUND.into();
        }
        Request::Ping { .. } => {}
        Request::Probe {
            payload,
            reply_bytes,
            ..
        } => {
            if !payload.bytes().all(|byte| byte == b'x') {
                return error(response["id"].as_str(), "synthetic_payload_only");
            }
            if reply_bytes > MAX_OUTBOUND {
                return error(response["id"].as_str(), "reply_too_large");
            }
            response["type"] = "probe".into();
            response["received_bytes"] = payload.len().into();
            response["payload"] = "".into();
            let overhead = serde_json::to_vec(&response)
                .expect("serializable response")
                .len();
            if reply_bytes != 0 {
                if (reply_bytes as usize) < overhead {
                    return error(response["id"].as_str(), "reply_too_small");
                }
                response["payload"] = "x".repeat(reply_bytes as usize - overhead).into();
            }
        }
        Request::LaunchProbe { .. } => {
            response["type"] = "launch_probe".into();
            response["ready"] = launch().into();
        }
    }
    response
}

pub fn serve(
    input: &mut impl Read,
    output: &mut impl Write,
    mut launch: impl FnMut() -> bool,
) -> Result<(), FrameError> {
    while let Some(body) = read_frame(input, MAX_INBOUND)? {
        let reply = dispatch(&body, &mut launch);
        let encoded = serde_json::to_vec(&reply).expect("serializable response");
        write_frame(output, &encoded, MAX_OUTBOUND)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct ProbeIdentity {
    pub chromium_id: String,
    pub chromium_key: String,
    pub firefox_id: String,
}

pub fn probe_identity() -> ProbeIdentity {
    serde_json::from_str(include_str!("../../../extension/probe-identity.json"))
        .expect("valid bundled probe identity")
}

pub fn caller_allowed(args: &[String]) -> bool {
    let identity = probe_identity();
    args.first().is_some_and(|origin| {
        origin.trim_end_matches('/') == format!("chrome-extension://{}", identity.chromium_id)
    }) || (args.len() >= 2 && args[1] == identity.firefox_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn framing_counts_utf8_bytes_and_reads_consecutive_messages() {
        let first = serde_json::to_vec(&json!({"text":"怪下载"})).unwrap();
        let second = br#"{"type":"ping"}"#;
        let mut stream = Vec::new();
        write_frame(&mut stream, &first, MAX_OUTBOUND).unwrap();
        write_frame(&mut stream, second, MAX_OUTBOUND).unwrap();
        assert_eq!(
            u32::from_ne_bytes(stream[..4].try_into().unwrap()) as usize,
            first.len()
        );
        let mut input = Cursor::new(stream);
        assert_eq!(read_frame(&mut input, MAX_INBOUND).unwrap().unwrap(), first);
        assert_eq!(
            read_frame(&mut input, MAX_INBOUND).unwrap().unwrap(),
            second
        );
        assert!(read_frame(&mut input, MAX_INBOUND).unwrap().is_none());
    }

    #[test]
    fn rejects_partial_headers_bodies_and_oversized_lengths_before_allocation() {
        for bytes in [
            vec![1, 0],
            vec![3, 0, 0, 0, b'{'],
            (MAX_INBOUND + 1).to_ne_bytes().to_vec(),
            vec![0; 4],
        ] {
            assert!(read_frame(&mut Cursor::new(bytes), MAX_INBOUND).is_err());
        }
        assert!(write_frame(&mut Vec::new(), &[0; 9], 8).is_err());
    }

    #[test]
    fn validates_versions_fields_and_ids_without_echoing_untrusted_data() {
        for body in [
            br#"{"v":9,"id":"test","type":"hello"}"#.as_slice(),
            br#"{"v":1,"id":"secret\n","type":"hello"}"#,
            br#"{"v":1,"id":"test","type":"hello","secret":"private"}"#,
            br#"{"type":"private"}"#,
        ] {
            let response = dispatch(body, &mut || panic!("invalid request launched app"));
            assert_eq!(response["type"], "error");
            assert!(!response.to_string().contains("private"));
            assert!(!response.to_string().contains("secret"));
        }
    }

    #[test]
    fn emits_exact_boundary_size_and_refuses_larger_replies() {
        let request = |size| {
            serde_json::to_vec(
                &json!({"v":1,"id":"test","type":"probe","payload":"xxx","reply_bytes":size}),
            )
            .unwrap()
        };
        let reply = dispatch(&request(MAX_OUTBOUND), &mut || false);
        assert_eq!(
            serde_json::to_vec(&reply).unwrap().len(),
            MAX_OUTBOUND as usize
        );
        assert_eq!(
            dispatch(&request(MAX_OUTBOUND + 1), &mut || false)["code"],
            "reply_too_large"
        );
    }

    #[test]
    fn only_the_launch_message_starts_the_app() {
        let mut launches = 0;
        for kind in ["hello", "ping", "launch_probe"] {
            let request = serde_json::to_vec(&json!({"v":1,"id":"test","type":kind})).unwrap();
            dispatch(&request, &mut || {
                launches += 1;
                true
            });
        }
        assert_eq!(launches, 1);
    }

    #[test]
    fn validates_the_registered_probe_callers() {
        let identity = probe_identity();
        assert!(caller_allowed(&[format!(
            "chrome-extension://{}/",
            identity.chromium_id
        )]));
        assert!(caller_allowed(&[
            "manifest.json".into(),
            identity.firefox_id
        ]));
        assert!(!caller_allowed(&["chrome-extension://unknown/".into()]));
        assert!(!caller_allowed(&[]));
    }
}
