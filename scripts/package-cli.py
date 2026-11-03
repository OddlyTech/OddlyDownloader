#!/usr/bin/env python3
"""Build a native CLI archive with its exact dependency notices and source material."""

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import runpy
import subprocess

from release_support import ROOT, TARGETS, dependency_materials, inspect_binary, json_bytes, sha256, write_archive


VALIDATION = runpy.run_path(str(ROOT / "scripts/validate-workspace.py"))


def run(command, **kwargs):
    return subprocess.run(
        command, cwd=ROOT, check=True, stdin=subprocess.DEVNULL,
        creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        **kwargs,
    )


def capture(command):
    return run(command, stdout=subprocess.PIPE).stdout.decode("utf-8").strip()


def timestamp():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def package(args, *, desktop=False):
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    report_path = output / "package-result.json"
    if report_path.exists() or (output / "build.jsonl").exists():
        raise FileExistsError("output already has build evidence; select a new output directory")
    report = {"status": "running", "started_at": timestamp(), "target": args.target, "steps": []}
    save = lambda: VALIDATION["save"](report_path, report)
    save()
    try:
        compiler = capture(["rustc", "--version", "--verbose"])
        host = next(line.removeprefix("host: ") for line in compiler.splitlines() if line.startswith("host: "))
        if host != args.target:
            raise ValueError("use a native runner matching the requested target")
        fingerprint = VALIDATION["source_digest"]()
        report["source_sha256"] = fingerprint
        offline = ["--offline"] if args.offline else []
        metadata = json.loads(capture([
            "cargo", "metadata", "--format-version", "1", "--locked", *offline,
            "--filter-platform", args.target,
        ]))
        package_name = "od-app" if desktop else "od-cli"
        product = "oddlydownloader" if desktop else "od-cli"
        package_info = next(p for p in metadata["packages"] if p["name"] == package_name and p["source"] is None)
        required = {product, "od-cli"} if desktop else {product}
        version = package_info["version"]
        tag = os.environ.get("GITHUB_REF", "")
        if tag.startswith("refs/tags/") and tag != f"refs/tags/v{version}":
            raise ValueError("tag and od-cli package version differ")
        profile = ["--release"] if args.profile == "release" else []
        # The explicit target overrides local Cargo defaults. JSON artifacts locate
        # the executable even when Cargo's build and target directories are moved.
        selection = ["-p", "od-app", "-p", "od-cli"] if desktop else ["-p", "od-cli"]
        command = ["cargo", "build", *selection, "--target", args.target, "--locked", *offline, *profile, "--message-format=json-render-diagnostics"]
        step = {"name": "build", "command": command, "started_at": timestamp(), "exit_code": None}
        report["steps"].append(step)
        save()
        print(f"Building {version} for {args.target}; logs: {output}", flush=True)
        with (output / "build.jsonl").open("xb") as stdout, (output / "build.stderr.log").open("xb") as stderr:
            try:
                run(command, stdout=stdout, stderr=stderr)
                step["exit_code"] = 0
            except subprocess.CalledProcessError as error:
                step["exit_code"] = error.returncode
                raise
            finally:
                step["finished_at"] = timestamp()
                save()
        compiled = {}
        executables = {}
        build_finished = False
        for line in (output / "build.jsonl").read_text(encoding="utf-8").splitlines():
            message = json.loads(line)
            if message["reason"] == "build-finished":
                build_finished = message["success"]
            if message["reason"] != "compiler-artifact":
                continue
            item = compiled.setdefault(message["package_id"], {"features": set(), "roles": set()})
            item["features"].update(message["features"])
            item["roles"].update(message["target"]["kind"])
            if message["target"]["name"] in required and message["executable"]:
                executables[message["target"]["name"]] = Path(message["executable"])
        if not build_finished or set(executables) != required:
            raise ValueError("Cargo did not report all required executables")
        if VALIDATION["source_digest"]() != fingerprint:
            raise ValueError("source changed while building; use a new output directory")
        for name, executable in executables.items():
            inspect_binary(executable, args.target)
            if capture([str(executable), "--version"]) != f"{name} {version}":
                raise ValueError("built executable version differs from package metadata")
        report["steps"].append({"name": "notices", "started_at": timestamp()})
        save()
        entries, dependencies = dependency_materials(metadata, compiled)
        suffix = ".exe" if "windows" in args.target else ""
        binary_name = product + suffix
        binary_names = sorted(name + suffix for name in executables)
        for name, executable in executables.items():
            entries[name + suffix] = executable.read_bytes()
        for name in ["LICENSE-MIT", "LICENSE-APACHE"]:
            entries[name] = (ROOT / name).read_bytes()
        entries["README.md"] = (ROOT / ("docs/桌面使用.md" if desktop else "docs/命令行使用.md")).read_bytes()
        if desktop:
            entries["CLI.md"] = (ROOT / "docs/命令行使用.md").read_bytes()
        entries["THIRD-PARTY.json"] = json_bytes({
            "scope": "此次原生构建报告的普通依赖、构建脚本和过程宏；可能多于最终链接的运行时代码。",
            "target": args.target, "packages": dependencies,
        })
        notices = ["# 第三方许可与源码\n", "本清单来自此次构建的 Cargo artifact 记录，包含构建脚本和过程宏。原许可证和版权声明按包保存在 licenses/；不以许可证表达式代替原文件。\n", "未修改的 MPL 包的原始 .crate 已随附于 sources/，可用 tar 工具解压，摘要与 Cargo.lock 一致。本地修改的宽松许可包保存在 vendor/，差异见 patches/。其他 registry 源码地址与精确校验值见 THIRD-PARTY.json。\n", "| 包 | 版本 | 许可 | 原文 |", "|---|---|---|---|"]
        for dependency in dependencies:
            links = "、".join(f"[{Path(path).name}]({path})" for path in dependency["licenses"])
            notices.append(f"| {dependency['name']} | {dependency['version']} | {dependency['license']} | {links} |")
        entries["THIRD-PARTY.md"] = ("\n".join(notices) + "\n").encode("utf-8")
        report["steps"][-1].update(finished_at=timestamp(), packages=len(dependencies))
        save()
        manifest = {
            "format_version": 1, "product": product, "version": version,
            "target": args.target, "profile": args.profile, "binary": binary_name,
            "rustc": compiler, "build_command": command,
            "source_revision": capture(["git", "rev-parse", "HEAD"]),
            "source_dirty": bool(capture(["git", "status", "--porcelain"])),
            "source_sha256": fingerprint, "lock_sha256": sha256((ROOT / "Cargo.lock").read_bytes()),
            "dependencies": len(dependencies),
            "files": [{"path": name, "bytes": len(data), "sha256": sha256(data)} for name, data in sorted(entries.items())],
        }
        if desktop:
            manifest.update(cli="od-cli" + suffix, executables=binary_names)
        entries["build.json"] = json_bytes(manifest)
        entries["SHA256SUMS"] = ("".join(f"{sha256(data)}  {name}\n" for name, data in sorted(entries.items()))).encode("utf-8")
        suffix = "" if args.profile == "release" else "-dev"
        stem = f"{product}-{version}-{args.target}{suffix}"
        archive = output / (stem + (".zip" if "windows" in args.target else ".tar.gz"))
        if VALIDATION["source_digest"]() != fingerprint:
            raise ValueError("source changed before packaging")
        write_archive(archive, stem, entries, binary_names)
        digest = sha256(archive.read_bytes())
        with Path(str(archive) + ".sha256").open("x", encoding="utf-8", newline="\n") as checksum:
            checksum.write(f"{digest}  {archive.name}\n")
        report.update(status="passed", archive=archive.name, sha256=digest, bytes=archive.stat().st_size, dependencies=len(dependencies))
        print(f"Packaged {archive.name}: {len(dependencies)} dependencies, SHA-256 {digest}", flush=True)
    except BaseException as error:
        report.update(status="failed", error=str(error))
        raise
    finally:
        report["finished_at"] = timestamp()
        save()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("--profile", choices=["dev", "release"], default="release")
    parser.add_argument("--output-dir", type=Path, default=ROOT / "dist/cli")
    parser.add_argument("--offline", action="store_true")
    package(parser.parse_args())
