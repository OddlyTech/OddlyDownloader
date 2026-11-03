#!/usr/bin/env python3
"""Verify extracted desktop and CLI binaries using an explicit headless local fixture."""

import argparse
from pathlib import Path
import runpy

from release_support import ROOT


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    report = args.report or args.archive.parent / "desktop-smoke.json"
    runpy.run_path(str(ROOT / "scripts/check-cli-package.py"))["smoke"](args.archive, report, desktop=True)
