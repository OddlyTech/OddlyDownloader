#!/usr/bin/env python3
"""Run the required checks and durably record each result for interrupted sessions."""

import argparse
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parent.parent


def timestamp():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def source_digest():
    result = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
    )
    digest = hashlib.sha256()
    suffixes = {".rs", ".toml", ".lock", ".ftl", ".js", ".json", ".html", ".css", ".py", ".nsi", ".nsh", ".yml", ".yaml"}
    for name in sorted(set(result.stdout.decode("utf-8").split("\0"))):
        if not name or (Path(name).suffix not in suffixes and not name.startswith(("licenses/", "packaging/"))):
            continue
        path = ROOT / name
        digest.update(name.encode("utf-8"))
        digest.update(b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def save(path, report):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=path.parent, delete=False
        ) as output:
            temporary = Path(output.name)
            json.dump(report, output, ensure_ascii=False, indent=2)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, path)
        temporary = None
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def run(args):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,79}", args.label):
        raise ValueError("label must contain 1-80 ASCII letters, digits, dashes or underscores")
    directory = ROOT / ".local" / "validation"
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / f"{args.label}-result.json"
    commands = [
        ("fmt", ["cargo", "fmt", "--all", "--check"]),
        ("advisory-scope", [sys.executable, "scripts/check-advisory-scope.py"]),
        ("script-tests", [sys.executable, "-m", "unittest", "discover", "-s", "scripts/tests"]),
        ("clippy", ["cargo", "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"]),
        ("test", ["cargo", "test", "--workspace", "--locked"]),
    ]
    if args.audit:
        offline = ["--offline"] if args.offline else []
        commands.extend([
            ("deny", ["cargo", "deny", "--locked", *offline, "check", "advisories", "bans", "licenses", "sources"]),
            ("headless-deny", [sys.executable, "scripts/check-headless-deps.py", *offline]),
        ])
    if path.exists() or any((directory / f"{args.label}-{name}.log").exists() for name, _ in commands):
        raise FileExistsError("validation label already exists; use a new label to retain earlier evidence")
    report = {
        "started_at": timestamp(),
        "finished_at": None,
        "status": "running",
        "source_sha256": source_digest(),
        "steps": [],
    }
    save(path, report)
    try:
        for name, command in commands:
            if source_digest() != report["source_sha256"]:
                raise RuntimeError("source changed during validation; rerun against stable files")
            log = directory / f"{args.label}-{name}.log"
            step = {
                "name": name,
                "command": command,
                "log": log.relative_to(ROOT).as_posix(),
                "started_at": timestamp(),
                "exit_code": None,
            }
            report["steps"].append(step)
            save(path, report)
            print(f"Starting {name}; log: {step['log']}", flush=True)
            started = time.monotonic()
            with log.open("xb") as output:
                result = subprocess.run(
                    command,
                    cwd=ROOT,
                    stdin=subprocess.DEVNULL,
                    stdout=output,
                    stderr=subprocess.STDOUT,
                    creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
                )
                output.flush()
                os.fsync(output.fileno())
            step.update(
                exit_code=result.returncode,
                finished_at=timestamp(),
                elapsed_seconds=round(time.monotonic() - started, 3),
            )
            save(path, report)
            print(f"{name}: exit {result.returncode}", flush=True)
            if result.returncode != 0:
                report["status"] = "failed"
                return result.returncode
        if source_digest() != report["source_sha256"]:
            raise RuntimeError("source changed during validation; results do not validate the current files")
        report["status"] = "passed"
        return 0
    except BaseException as error:
        report["status"] = "interrupted" if isinstance(error, KeyboardInterrupt) else "failed"
        report["error"] = str(error)
        raise
    finally:
        report["finished_at"] = timestamp()
        save(path, report)
        print(f"Result: {path.relative_to(ROOT).as_posix()}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--label", required=True, help="unique label for logs and the result file")
    parser.add_argument("--audit", action="store_true", help="also run root and headless dependency audits")
    parser.add_argument("--offline", action="store_true", help="use the cached advisory database for audits")
    sys.exit(run(parser.parse_args()))
