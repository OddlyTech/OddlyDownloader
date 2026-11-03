"""Audit the CLI dependency graph without any advisory exemptions."""

import argparse
import re
import subprocess
import tempfile
import tomllib
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    original = (root / "deny.toml").read_text(encoding="utf-8")
    policy = tomllib.loads(original)
    advisories = policy["advisories"]
    if set(advisories) != {"version", "yanked", "ignore"}:
        raise ValueError("Review new advisory policy fields before generating the strict policy")
    strict, count = re.subn(
        r"(?ms)^\[advisories\]\s*\n.*?(?=^\[|\Z)",
        '[advisories]\nversion = 2\nyanked = "deny"\nignore = []\n\n',
        original,
    )
    if count != 1:
        raise ValueError("Expected exactly one advisory policy")
    expected = {**policy, "advisories": {**advisories, "ignore": []}}
    if tomllib.loads(strict) != expected:
        raise ValueError("Strict policy changed more than the advisory exemptions")
    with tempfile.TemporaryDirectory(prefix="od-headless-audit-") as directory:
        config = Path(directory) / "deny.toml"
        config.write_text(strict, encoding="utf-8")
        command = [
            "cargo", "deny", "--manifest-path", str(root / "crates/od-cli/Cargo.toml"),
            "--config", str(config), "--locked",
        ]
        if args.offline:
            command.append("--offline")
        result = subprocess.run(
            command + ["check", "advisories", "bans", "licenses", "sources"],
            cwd=root,
            check=False,
        )
        raise SystemExit(result.returncode)


if __name__ == "__main__":
    main()
