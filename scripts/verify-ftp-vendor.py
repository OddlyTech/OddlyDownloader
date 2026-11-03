#!/usr/bin/env python3
"""Verify the narrow suppaftp transport patch and its exact upstream licenses."""

import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import tarfile
import tempfile
import urllib.request


REVISION = "18e0a88b0047dcffbf778c59ed5900b7e19251db"
ARCHIVE_SHA256 = "2b58fcf921745cca6f0127c9f822069947da8c6dbeff52e9004750bcc448171f"
CHANGED = {
    "src/async_ftp.rs",
    "src/async_ftp/tokio_ftp.rs",
    "src/async_ftp/tokio_ftp/data_stream.rs",
    "src/async_ftp/tokio_ftp/tls.rs",
    "src/async_ftp/tokio_ftp/tls/rustls.rs",
}
ADDED = {"src/async_ftp/tokio_ftp/socket.rs"}
LICENSES = {
    "LICENSE-MIT": "4e883a0c89656afe3aaa559b3d4096a8aaa7534f00937f1c0054e231b2928078",
    "LICENSE-APACHE": "c6596eb7be8581c18be736c846fb9173b69eccf6ef94c5135893ec56bd92ba08",
}


def files(directory):
    found = {}
    for path in directory.rglob("*"):
        relative = path.relative_to(directory)
        if relative.parts[0] in {".github", ".cargo-ok", "Cargo.lock", "target"}:
            continue
        if path.is_symlink():
            raise ValueError(f"symlink is not allowed: {relative}")
        if path.is_file():
            found[relative.as_posix()] = path.read_bytes()
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path)
    parser.add_argument("--fetch", action="store_true", help="fetch and checksum the pinned registry archive if it is not cached")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    if args.upstream is None:
        cargo = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        sources = list((cargo / "registry/src").glob("*/suppaftp-12.2.1"))
        if not sources:
            if not args.fetch:
                parser.error("fetch suppaftp@12.2.1 from crates.io, use --fetch, or pass --upstream")
            with tempfile.TemporaryDirectory(prefix="od-ftp-vendor-") as temporary:
                data = urllib.request.urlopen(
                    "https://static.crates.io/crates/suppaftp/suppaftp-12.2.1.crate", timeout=30
                ).read(4 * 1024 * 1024)
                if hashlib.sha256(data).hexdigest() != ARCHIVE_SHA256:
                    raise ValueError("registry archive checksum mismatch")
                archive = Path(temporary) / "upstream.crate"
                archive.write_bytes(data)
                with tarfile.open(archive) as package:
                    package.extractall(temporary, filter="data")
                verify(root, Path(temporary) / "suppaftp-12.2.1")
            return
        args.upstream = sources[0]
    verify(root, args.upstream)


def verify(root, upstream):
    before = files(upstream)
    after = files(root / "vendor/suppaftp")
    if json.loads(before[".cargo_vcs_info.json"])["git"]["sha1"] != REVISION:
        raise ValueError("unexpected upstream revision")
    if after.keys() != before.keys() | ADDED | LICENSES.keys():
        raise ValueError("unexpected vendor file list")
    for name, expected in LICENSES.items():
        if hashlib.sha256(after[name]).hexdigest() != expected:
            raise ValueError(f"upstream license changed: {name}")
    patch = ""
    count = 0
    for name in sorted(before.keys() | ADDED):
        original = before.get(name, b"")
        current = after[name]
        if name not in CHANGED | ADDED:
            if original != current:
                raise ValueError(f"unexpected source modification: {name}")
            continue
        old = original.decode("utf-8").replace("\r\n", "\n")
        new = current.decode("utf-8").replace("\r\n", "\n")
        if old == new:
            continue
        count += 1
        patch += f"diff --git a/{name} b/{name}\n"
        patch += "".join(difflib.unified_diff(
            old.splitlines(keepends=True), new.splitlines(keepends=True),
            fromfile=f"a/{name}" if name in before else "/dev/null", tofile=f"b/{name}",
        ))
    saved = (root / "patches/suppaftp-tunnels.patch").read_text(encoding="utf-8")
    if saved != patch:
        raise ValueError("saved patch differs from the vendor changes")
    print(f"Verified {len(after)} vendor files, {count} transport changes, and both upstream licenses.")


if __name__ == "__main__":
    main()
