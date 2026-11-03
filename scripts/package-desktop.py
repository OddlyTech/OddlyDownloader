#!/usr/bin/env python3
"""Package the native desktop application and CLI with exact build evidence."""

import argparse
from pathlib import Path
import runpy

from release_support import ROOT, TARGETS


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("--profile", choices=["dev", "release"], default="release")
    parser.add_argument("--output-dir", type=Path, default=ROOT / "dist/desktop")
    parser.add_argument("--offline", action="store_true")
    runpy.run_path(str(ROOT / "scripts/package-cli.py"))["package"](parser.parse_args(), desktop=True)
