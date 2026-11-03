//! Stdio must contain native message frames only, including on Windows.

use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args != ["--stdio-probe"] && !od_nmhost::caller_allowed(&args) {
        eprintln!("unapproved native messaging caller");
        return ExitCode::from(2);
    }
    let result = od_nmhost::serve(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
        launch_probe,
    );
    if result.is_err() {
        eprintln!("native messaging frame rejected or stream interrupted");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn launch_probe() -> bool {
    try_launch_probe().unwrap_or(false)
}

fn try_launch_probe() -> std::io::Result<bool> {
    let executable = std::env::current_exe()?;
    let Some(parent) = executable.parent() else {
        return Ok(false);
    };
    let app = parent.join(format!("oddlydownloader{}", std::env::consts::EXE_SUFFIX));
    let response = tempfile::Builder::new()
        .prefix("od-startup-probe-")
        .suffix(".json")
        .tempfile()?;
    let mut command = Command::new(app);
    command
        .arg("--native-probe")
        .arg(response.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let bytes = std::fs::read(response.path())?;
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                return Ok(value["v"] == od_core::PROTOCOL_VERSION && value["ready"] == true);
            }
            Ok(Some(_)) => return Ok(false),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(false);
            }
        }
    }
}
