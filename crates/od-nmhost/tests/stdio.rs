use std::io::Write as _;
use std::process::{Command, Stdio};

#[test]
fn real_host_process_speaks_only_length_prefixed_json() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_od-nmhost"));
    command
        .arg("--stdio-probe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().unwrap();
    let request = br#"{"v":1,"id":"process-test","type":"hello"}"#;
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(&(request.len() as u32).to_ne_bytes())
        .unwrap();
    input.write_all(request).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let mut cursor = std::io::Cursor::new(output.stdout);
    let body = od_nmhost::read_frame(&mut cursor, od_nmhost::MAX_OUTBOUND)
        .unwrap()
        .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["id"], "process-test");
    assert_eq!(response["type"], "hello");
    assert!(
        od_nmhost::read_frame(&mut cursor, od_nmhost::MAX_OUTBOUND)
            .unwrap()
            .is_none()
    );
}
