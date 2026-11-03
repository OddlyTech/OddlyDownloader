#!/usr/bin/env python3
"""Verify a CLI archive and exercise its extracted executable against loopback HTTP."""

import argparse
import datetime as dt
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import threading
import time

from release_support import ROOT, extract_verified, sha256


SAVE = runpy.run_path(str(ROOT / "scripts/validate-workspace.py"))["save"]
TOKEN = "package-smoke-synthetic-token"
PAYLOAD = bytes(range(256)) * (16 * 1024 * 1024 // 256)


class Fixture(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self):
        self.release = threading.Event()
        self.ranges = []
        self.errors = []
        self.lock = threading.Lock()
        super().__init__(("127.0.0.1", 0), Handler)

    def handle_error(self, _request, _client_address):
        with self.lock:
            self.errors.append(type(sys.exception()).__name__)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.settimeout(15)

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            # Pause and process shutdown intentionally close pooled connections.
            pass

    def log_message(self, *_args):
        pass

    def do_HEAD(self):
        self.respond(False)

    def do_GET(self):
        self.respond(True)

    def respond(self, body):
        start, end = 0, len(PAYLOAD) - 1
        value = self.headers.get("Range")
        if value:
            match = re.fullmatch(r"bytes=(\d+)-(\d*)", value)
            if not match:
                self.send_error(416)
                return
            start = int(match[1])
            end = int(match[2]) if match[2] else end
            if start > end or end >= len(PAYLOAD):
                self.send_error(416)
                return
        with self.server.lock:
            self.server.ranges.append((start, end, body))
        self.send_response(206 if value else 200)
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("ETag", '"od-package-fixture-v1"')
        if value:
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(PAYLOAD)}")
        self.end_headers()
        if not body:
            return
        offset = start
        try:
            while offset <= end:
                if offset - start >= 1024 * 1024:
                    if not self.server.release.wait(45):
                        return
                stop = min(offset + 64 * 1024, end + 1)
                self.wfile.write(PAYLOAD[offset:stop])
                offset = stop
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass


def smoke(archive, report_path, *, desktop=False):
    if report_path.exists():
        raise FileExistsError("smoke report already exists; preserve it and choose another path")
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report = {"status": "running", "archive": archive.name, "steps": [], "started_at": dt.datetime.now(dt.timezone.utc).isoformat()}
    SAVE(report_path, report)

    def record(name, **detail):
        report["steps"].append({"name": name, **detail})
        SAVE(report_path, report)
        print(f"Passed: {name}", flush=True)

    try:
        report["archive_sha256"] = sha256(archive.read_bytes())
        with tempfile.TemporaryDirectory(prefix="od-cli-package-") as directory:
            work = Path(directory)
            root, manifest = extract_verified(archive, work / "unpacked")
            if sha256(archive.read_bytes()) != report["archive_sha256"]:
                raise ValueError("archive changed during extraction")
            report.update(product=manifest["product"], version=manifest["version"], target=manifest["target"])
            if manifest["product"] != ("oddlydownloader" if desktop else "od-cli"):
                raise ValueError("package product does not match the selected smoke check")
            binary_name = manifest["cli"] if desktop else manifest["binary"]
            if desktop and binary_name not in manifest["executables"]:
                raise ValueError("desktop CLI is not in the verified executable list")
            binary = root / binary_name
            record("archive_integrity", target=manifest["target"], files=len(manifest["files"]))
            profile = work / "profile"
            downloads = work / "downloads"
            options = {
                "stdin": subprocess.DEVNULL, "stdout": subprocess.PIPE,
                "stderr": subprocess.PIPE, "cwd": work,
                "creationflags": subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
                "env": {**os.environ, "RUST_LOG": "trace", "NO_PROXY": "127.0.0.1"},
            }

            def invoke(*arguments, check=True, raw=False):
                result = subprocess.run(
                    [str(binary), "--data-dir", str(profile), "--no-start", *map(str, arguments)],
                    timeout=20, **options,
                )
                if TOKEN.encode() in result.stdout + result.stderr:
                    raise AssertionError("a CLI reply or error exposed the synthetic query token")
                if check and result.returncode:
                    raise AssertionError(f"packaged CLI failed: {result.stderr.decode('utf-8', errors='replace')}")
                if raw or not check:
                    return result
                return json.loads(result.stdout)

            version = invoke("--version", raw=True).stdout.decode().strip()
            assert version == f"od-cli {manifest['version']}", version
            record("executable_version", version=version)
            if desktop:
                main_version = subprocess.run(
                    [str(root / manifest["binary"]), "--version"], timeout=20, check=True,
                    **options,
                ).stdout.decode("utf-8").strip()
                assert main_version == f"oddlydownloader {manifest['version']}", main_version
                record("desktop_executable_version", version=main_version)
            server = Fixture()
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
            thread.start()
            child = None
            log_path = report_path.with_suffix(".daemon.log")
            with log_path.open("xb") as log:
                try:
                    def start():
                        nonlocal child
                        program = root / manifest["binary"] if desktop else binary
                        arguments = ["--headless"] if desktop else ["daemon"]
                        child = subprocess.Popen(
                            [str(program), "--data-dir", str(profile), *arguments],
                            **{**options, "stdout": subprocess.DEVNULL, "stderr": log},
                        )
                        deadline = time.monotonic() + 20
                        while invoke("list", check=False).returncode:
                            if child.poll() is not None or time.monotonic() >= deadline:
                                raise AssertionError("packaged daemon did not start")
                            time.sleep(0.05)

                    def stop():
                        nonlocal child
                        invoke("shutdown")
                        assert child.wait(timeout=15) == 0, "packaged daemon failed during shutdown"
                        child = None

                    def wait_for(task_id, predicate):
                        deadline = time.monotonic() + 30
                        while True:
                            task = invoke("info", task_id)["task"]
                            if predicate(task):
                                return task
                            if task["state"] == "failed" or time.monotonic() >= deadline:
                                raise AssertionError(f"packaged task did not reach expected state: {task['state']}")
                            time.sleep(0.08)

                    start()
                    url = f"http://127.0.0.1:{server.server_port}/fixture.bin?token={TOKEN}"
                    added = invoke("add", url, "--dir", downloads, "--name", "package-下载.bin", "--connections", 4, "--proxy", "direct", "--checksum", "sha256:" + sha256(PAYLOAD), "--queued")
                    task_id = added["task"]["id"]
                    assert added["task"]["state"] == "paused"
                    invoke("resume", task_id)
                    wait_for(task_id, lambda task: task["done_bytes"] >= 1024 * 1024)
                    invoke("pause", task_id)
                    paused = wait_for(task_id, lambda task: task["state"] == "paused")
                    assert 0 < paused["done_bytes"] < len(PAYLOAD)
                    target = downloads / "package-下载.bin"
                    checkpoint = json.loads(Path(str(target) + ".odpart.json").read_text(encoding="utf-8"))
                    resume_offsets = {segment["done"] for segment in checkpoint["segments"] if segment["start"] < segment["done"] < segment["end"]}
                    assert resume_offsets, "fixture did not leave a partially completed segment"
                    stop()
                    record("download_pause_and_shutdown", saved_bytes=paused["done_bytes"])
                    start()
                    restored = invoke("info", task_id)["task"]
                    assert restored["state"] == "paused"
                    with server.lock:
                        offset = len(server.ranges)
                    server.release.set()
                    invoke("resume", task_id)
                    completed = wait_for(task_id, lambda task: task["state"] == "completed")
                    assert target.read_bytes() == PAYLOAD
                    assert completed["done_bytes"] == len(PAYLOAD)
                    with server.lock:
                        assert any(start in resume_offsets and body for start, _, body in server.ranges[offset:]), "restart did not resume at a saved offset"
                    assert not Path(str(target) + ".odpart").exists()
                    assert not Path(str(target) + ".odpart.json").exists()
                    invoke("remove", task_id)
                    assert target.is_file(), "default removal deleted the completed file"
                    invoke("restore", task_id)
                    assert invoke("info", task_id)["task"]["state"] == "completed"
                    stop()
                    record("restart_resume_and_byte_verification", bytes=len(PAYLOAD), sha256=sha256(PAYLOAD))
                finally:
                    server.release.set()
                    if child is not None and child.poll() is None:
                        try:
                            invoke("shutdown", check=False)
                            child.wait(timeout=10)
                        except (subprocess.TimeoutExpired, OSError):
                            child.kill()
                            child.wait(timeout=10)
                    server.shutdown()
                    server.server_close()
                    thread.join(timeout=5)
            assert TOKEN.encode() not in log_path.read_bytes(), "daemon log exposed the synthetic query token"
            assert not server.errors, f"unexpected fixture thread errors: {server.errors}"
            record("query_privacy_and_process_cleanup")
        # Cleanup is part of success, including Windows file-handle release.
        report["status"] = "passed"
    except BaseException as error:
        report.update(status="failed", error=str(error))
        raise
    finally:
        report["finished_at"] = dt.datetime.now(dt.timezone.utc).isoformat()
        SAVE(report_path, report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    smoke(args.archive.resolve(), (args.report or args.archive.parent / "package-smoke.json").resolve())
