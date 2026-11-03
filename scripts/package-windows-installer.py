#!/usr/bin/env python3
"""Compile a current-user NSIS installer without executing it or registering the app."""

import argparse
import datetime as dt
from pathlib import Path
import runpy

from release_support import ROOT, sha256
from windows_installer import compile_installer, prepare


def package(args):
    output = args.output_dir.resolve()
    if output.exists() and any(output.iterdir()):
        raise FileExistsError("installer output directory must be empty")
    output.mkdir(parents=True, exist_ok=True)
    validation = runpy.run_path(str(ROOT / "scripts/validate-workspace.py"))
    digest = validation["source_digest"]()
    report = {"status": "running", "source_sha256": digest, "installer_executed": False,
              "started_at": dt.datetime.now(dt.timezone.utc).isoformat()}
    report_path = output / "installer-result.json"
    validation["save"](report_path, report)
    try:
        inputs = output / "inputs"
        plan = prepare(args.archive, args.smoke_report, inputs)
        report.update(version=plan["version"], target=plan["target"], profile=plan["profile"],
                      archive_sha256=plan["archive_sha256"], smoke_sha256=plan["smoke_sha256"],
                      payload_source_sha256=plan["payload_source_sha256"], installed_files=len(plan["files"]))
        validation["save"](report_path, report)
        result = compile_installer(inputs, args.nsis_archive)
        if validation["source_digest"]() != digest:
            raise ValueError("installer sources changed during compilation")
        suffix = "-dev" if plan["profile"] == "dev" else ""
        name = f"oddlydownloader-{plan['version']}-{plan['target']}{suffix}-nsis.exe"
        installer = output / name
        (inputs / "oddlydownloader-nsis.exe").rename(installer)
        Path(str(installer) + ".sha256").write_text(f"{result['sha256']}  {name}\n", encoding="utf-8")
        report.update(result, status="passed", installer=name,
                      plan_sha256=sha256((inputs / "plan.json").read_bytes()))
        print(f"Compiled {name}: {result['bytes']} bytes; installer was not executed", flush=True)
    except BaseException as error:
        report.update(status="failed", error=str(error))
        raise
    finally:
        report["finished_at"] = dt.datetime.now(dt.timezone.utc).isoformat()
        validation["save"](report_path, report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--smoke-report", type=Path, required=True)
    parser.add_argument("--nsis-archive", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "dist/windows-installer")
    package(parser.parse_args())
