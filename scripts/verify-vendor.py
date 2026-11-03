"""Verify the uTP vendor copy against a pristine registry source and its patch."""

import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import tarfile
import tempfile
import urllib.request


REVISION = "c26f57b2debbe35ed0ace1ad419de529f7a5bf95"
ARCHIVE_SHA256 = "4f3bfdc73944bc76cab24d5690a98816770040a654c449edf5ff2b9ba22626aa"


def files(directory):
    excluded = {".github", ".cargo-ok", "Cargo.lock"}
    found = {}
    for path in directory.rglob("*"):
        relative = path.relative_to(directory)
        if relative.parts[0] in excluded:
            continue
        if path.is_symlink():
            raise ValueError(f"symlink is not allowed: {relative}")
        if path.is_file():
            found[relative.as_posix()] = path.read_bytes()
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path)
    parser.add_argument("--fetch", action="store_true", help="fetch the checksummed original registry package when it is not cached")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    if args.upstream is None:
        cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        sources = list((cargo_home / "registry/src").glob("*/librqbit-utp-0.7.0"))
        if not sources:
            if not args.fetch:
                parser.error("fetch librqbit-utp@0.7.0 from crates.io, use --fetch, or pass --upstream")
            with tempfile.TemporaryDirectory(prefix="od-utp-vendor-") as temporary:
                with urllib.request.urlopen(
                    "https://static.crates.io/crates/librqbit-utp/librqbit-utp-0.7.0.crate", timeout=30
                ) as response:
                    data = response.read(4 * 1024 * 1024)
                if hashlib.sha256(data).hexdigest() != ARCHIVE_SHA256:
                    raise ValueError("registry archive checksum mismatch")
                archive = Path(temporary) / "upstream.crate"
                archive.write_bytes(data)
                with tarfile.open(archive) as package:
                    package.extractall(temporary, filter="data")
                verify(root, Path(temporary) / "librqbit-utp-0.7.0")
            return
        args.upstream = sources[0]
    verify(root, args.upstream)


def verify(root, upstream):
    before = files(upstream)
    if json.loads(before[".cargo_vcs_info.json"])["git"]["sha1"] != REVISION:
        raise ValueError("unexpected upstream revision")
    after = files(root / "vendor/librqbit-utp")
    if before.keys() != after.keys():
        raise ValueError("vendor file list differs from the upstream registry source")
    patch = ""
    changes = {
        "Cargo.toml": ('[dependencies.ringbuf]\nversion = "0.4.7"', '[dependencies.ringbuf]\nversion = "0.5.2"'),
        "Cargo.toml.orig": ('ringbuf = "0.4.7"', 'ringbuf = "0.5.2"'),
    }
    for name in sorted(before):
        original = before[name]
        if name not in changes:
            if original != after[name]:
                raise ValueError(f"unexpected source modification: {name}")
            continue
        text = original.decode("utf-8").replace("\r\n", "\n")
        old, new = changes[name]
        if text.count(old) != 1:
            raise ValueError(f"unexpected upstream dependency declaration: {name}")
        expected = text.replace(old, new)
        actual = after[name].decode("utf-8").replace("\r\n", "\n")
        if expected != actual:
            raise ValueError(f"unexpected manifest modification: {name}")
        patch += f"diff --git a/{name} b/{name}\n"
        patch += "".join(difflib.unified_diff(text.splitlines(keepends=True), actual.splitlines(keepends=True),
                                            fromfile=f"a/{name}", tofile=f"b/{name}"))
    saved_patch = (root / "patches/librqbit-utp-ringbuf.patch").read_text(encoding="utf-8")
    if patch != saved_patch:
        raise ValueError("saved patch does not match the vendor changes")
    print(f"Verified {len(after)} vendor files; only the two ringbuf declarations differ.")


if __name__ == "__main__":
    main()
