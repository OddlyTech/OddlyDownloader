"""Exercise the built native host and its sibling app without opening a window."""

import argparse
import json
import os
from pathlib import Path
import struct
import subprocess
import time


def frame(message):
    body = json.dumps(message, separators=(",", ":")).encode("utf-8")
    return struct.pack("=I", len(body)) + body


def responses(data):
    result = []
    offset = 0
    while offset < len(data):
        if len(data) - offset < 4:
            raise ValueError("truncated response header")
        length, = struct.unpack_from("=I", data, offset)
        offset += 4
        if not 0 < length <= 1024 * 1024 or offset + length > len(data):
            raise ValueError("invalid response length")
        result.append((json.loads(data[offset:offset + length]), length))
        offset += length
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    args = parser.parse_args()
    suffix = ".exe" if os.name == "nt" else ""
    binary_dir = args.bin_dir.resolve()
    host = binary_dir / f"od-nmhost{suffix}"
    app = binary_dir / f"oddlydownloader{suffix}"
    if not host.is_file() or not app.is_file():
        parser.error("build od-nmhost and od-app into the supplied directory first")
    requests = [
        {"v": 1, "id": "hello", "type": "hello"},
        {"v": 1, "id": "boundary", "type": "probe", "payload": "x" * 1024,
         "reply_bytes": 1024 * 1024},
        {"v": 1, "id": "startup", "type": "launch_probe"},
        {"v": 1, "id": "after-startup", "type": "ping"},
    ]
    started = time.monotonic()
    output = subprocess.run(
        [str(host), "--stdio-probe"],
        input=b"".join(frame(request) for request in requests),
        capture_output=True,
        timeout=15,
        creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        check=True,
    )
    elapsed = time.monotonic() - started
    if output.stderr:
        raise ValueError("native host emitted unexpected diagnostics")
    replies = responses(output.stdout)
    if len(replies) != len(requests):
        raise ValueError("native response count differs")
    for request, (reply, _) in zip(requests, replies, strict=True):
        if reply.get("id") != request["id"] or reply.get("v") != 1:
            raise ValueError("native response identity differs")
    hello, boundary, startup, ping = (reply for reply, _ in replies)
    if hello.get("type") != "hello" or hello.get("host") != "com.oddlydownloader.p0_probe":
        raise ValueError("unexpected probe host")
    if type(hello.get("host_pid")) is not int or hello["host_pid"] <= 0:
        raise ValueError("missing host process identity")
    if (boundary.get("type") != "probe" or replies[1][1] != 1024 * 1024
            or boundary.get("received_bytes") != 1024
            or set(boundary.get("payload", "")) != {"x"}):
        raise ValueError("boundary response differs")
    if startup.get("type") != "launch_probe" or startup.get("ready") is not True:
        raise ValueError("the sibling app did not acknowledge headless startup")
    if ping.get("type") != "pong" or any(reply.get("host_pid") != hello.get("host_pid")
                                         for reply, _ in replies):
        raise ValueError("host continuity check failed")
    print(json.dumps({
        "frames": len(replies), "host": hello["host"], "app_ready": True,
        "boundary_reply_bytes": replies[1][1], "same_host_process": True,
        "elapsed_seconds": elapsed,
    }, indent=2))


if __name__ == "__main__":
    main()
