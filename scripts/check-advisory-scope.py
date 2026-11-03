#!/usr/bin/env python3
"""Enforce the exact maintenance-advisory scope approved in decision 31."""

from pathlib import Path
import tomllib


ROOT = Path(__file__).resolve().parent.parent
APPROVED = {
    "RUSTSEC-2024-0384": ("instant", "0.1.13"),
    "RUSTSEC-2024-0436": ("paste", "1.0.15"),
    "RUSTSEC-2026-0206": ("rustybuzz", "0.20.1"),
    "RUSTSEC-2026-0192": ("ttf-parser", "0.25.1"),
    "RUSTSEC-2026-0371": ("zbus_names", "4.3.5"),
    "RUSTSEC-2026-0370": ("zvariant", "5.15.1"),
    "RUSTSEC-2026-0372": ("zvariant_derive", "5.15.1"),
}


def validate_scope(policy, lock):
    advisories = policy["advisories"]
    if set(advisories) != {"version", "yanked", "ignore"} or advisories["version"] != 2 or advisories["yanked"] != "deny":
        raise ValueError("advisory policy changed; review its scope before proceeding")
    actual = set()
    for exception in advisories["ignore"]:
        if not isinstance(exception, dict) or set(exception) != {"id", "reason"} or not exception["reason"]:
            raise ValueError("each advisory exception requires an explicit ID and reason")
        advisory = exception["id"]
        if advisory not in APPROVED or advisory in actual:
            raise ValueError(f"unapproved or duplicated advisory exception: {advisory}")
        actual.add(advisory)
    expected = set()
    for advisory, (name, version) in APPROVED.items():
        packages = [package for package in lock["package"] if package["name"] == name]
        if not packages:
            continue
        if len(packages) != 1 or packages[0]["version"] != version or packages[0].get("source") != "registry+https://github.com/rust-lang/crates.io-index":
            raise ValueError(f"maintenance exception only covers unchanged registry {name}@{version}; review the new dependency")
        expected.add(advisory)
    if actual != expected:
        raise ValueError(f"exception list differs from present approved packages: missing={sorted(expected - actual)}, unused={sorted(actual - expected)}")
    return len(expected)


def main():
    policy = tomllib.loads((ROOT / "deny.toml").read_text(encoding="utf-8"))
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    count = validate_scope(policy, lock)
    print(f"Verified {count} approved maintenance advisories at their exact registry versions; new advisories and vulnerabilities are not exempted.")


if __name__ == "__main__":
    main()
