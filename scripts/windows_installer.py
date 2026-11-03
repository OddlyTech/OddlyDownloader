"""Prepare bounded NSIS inputs from a verified native desktop archive."""

import configparser
import io
import json
import ntpath
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import zipfile

from release_support import ROOT, extract_verified, json_bytes, relative_name, sha256


TARGET = "x86_64-pc-windows-msvc"
MARKER = ".oddlydownloader-install.ini"
UNINSTALLER = "oddlydownloader-remove.exe"
TOOL_LICENSE = "licenses/installer/nsis-3.13-COPYING.txt"
RESERVED = {name.casefold() for name in [MARKER, UNINSTALLER, TOOL_LICENSE]}
LANGUAGES = {
    "en-US": ("English", "LANG_ENGLISH"),
    "zh-CN": ("SimpChinese", "LANG_SIMPCHINESE"),
    "zh-TW": ("TradChinese", "LANG_TRADCHINESE"),
    "ja-JP": ("Japanese", "LANG_JAPANESE"),
}
MESSAGES = {
    "installer-product-name", "installer-file-description", "installer-section", "installer-invalid-directory",
    "installer-busy", "installer-failed", "installer-rollback-failed",
    "installer-uninstall-failed", "installer-cleanup-warning", "installer-requires-windows64",
}
SMOKE_STEPS = {
    "archive_integrity", "executable_version", "desktop_executable_version",
    "download_pause_and_shutdown", "restart_resume_and_byte_verification",
    "query_privacy_and_process_cleanup",
}


def windows_name(name):
    """Reject Win32 aliases and syntax before any NSIS input or file is created."""
    path = relative_name(name)
    if len(name.encode("utf-16-le")) // 2 > 180:
        raise ValueError("installer member path is too long")
    for part in path.parts:
        if (part.endswith((".", " ")) or any(ord(char) < 32 or char in '<>"|?*' for char in part)
                or ntpath.isreserved(part)
                or part.casefold().startswith(".od-install-")):
            raise ValueError("installer member is not an unambiguous Windows path")
    return path


def check_names(names):
    seen = set()
    for name in names:
        windows_name(name)
        key = name.casefold()
        if key in seen:
            raise ValueError("case-insensitive installer member collision")
        seen.add(key)
    for name in names:
        if any(parent.as_posix().casefold() in seen for parent in relative_name(name).parents if str(parent) != "."):
            raise ValueError("installer file conflicts with a parent directory")


def nsis_string(value):
    if any(ord(char) < 32 for char in value):
        raise ValueError("NSIS text must be a single line")
    return '"' + value.replace("$", "$$").replace('"', '$\\"') + '"'


def read_messages(path):
    messages = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        match = re.fullmatch(r"([a-z][a-z0-9-]*) = (.+)", line)
        if not match or any(char in match[2] for char in "{}") or match[1] in messages:
            raise ValueError("installer Fluent resources require unique, plain single-line messages")
        messages[match[1]] = match[2]
    if messages.keys() != MESSAGES:
        raise ValueError("installer Fluent message keys differ")
    return messages


def validate_manifest(manifest):
    if (manifest.get("format_version") != 1 or manifest.get("product") != "oddlydownloader"
            or manifest.get("target") != TARGET or manifest.get("profile") not in {"dev", "release"}
            or manifest.get("binary") != "oddlydownloader.exe" or manifest.get("cli") != "od-cli.exe"
            or sorted(manifest.get("executables", [])) != ["od-cli.exe", "oddlydownloader.exe"]):
        raise ValueError("installer requires a native Windows desktop package")
    match = re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", manifest["version"])
    if not match or any(int(value) > 65535 for value in match.groups()):
        raise ValueError("package version cannot be represented by Windows version information")
    for field in ["source_sha256", "lock_sha256"]:
        if not re.fullmatch(r"[0-9a-f]{64}", manifest.get(field, "")):
            raise ValueError("package is missing build provenance")
    return ".".join(match.groups()) + ".0"


def check_smoke(report, archive_digest, manifest):
    if (report.get("status") != "passed" or report.get("archive_sha256") != archive_digest
            or report.get("product") != "oddlydownloader" or report.get("target") != TARGET
            or report.get("version") != manifest["version"]):
        raise ValueError("a passed desktop smoke report for this exact archive is required")
    steps = report.get("steps", [])
    if {item.get("name") for item in steps} != SMOKE_STEPS or len(steps) != len(SMOKE_STEPS):
        raise ValueError("desktop smoke report is incomplete")
    by_name = {item["name"]: item for item in steps}
    if (by_name["executable_version"].get("version") != f"od-cli {manifest['version']}"
            or by_name["desktop_executable_version"].get("version") != f"oddlydownloader {manifest['version']}"):
        raise ValueError("desktop smoke executable versions differ")


def verify_notices(root, manifest):
    required = {"LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY.json", "THIRD-PARTY.md", "README.md", "CLI.md"}
    files = {item["path"] for item in manifest["files"]}
    if not required.issubset(files):
        raise ValueError("desktop package is missing release materials")
    notices = json.loads((root / "THIRD-PARTY.json").read_text(encoding="utf-8"))
    packages = notices.get("packages", [])
    if notices.get("target") != TARGET or not packages or len(packages) != manifest.get("dependencies"):
        raise ValueError("desktop dependency notice count differs from the build")
    for package in packages:
        if not package.get("licenses") or any(path not in files for path in package["licenses"]):
            raise ValueError("desktop dependency is missing an original notice")
        if package.get("bundled_source") and package["bundled_source"] not in files:
            raise ValueError("desktop dependency is missing its bundled source")


def prepare(archive, smoke_path, destination, *, resources=None):
    """No executable is run; the smoke report only binds earlier local evidence."""
    archive, destination = Path(archive).resolve(), Path(destination).resolve()
    resources = resources or ROOT / "packaging/windows"
    if archive.suffix.lower() != ".zip":
        raise ValueError("Windows installer input must be a desktop zip")
    if destination.exists() and any(destination.iterdir()):
        raise FileExistsError("installer input directory must be empty")
    destination.mkdir(parents=True, exist_ok=True)
    digest = sha256(archive.read_bytes())
    smoke = json.loads(Path(smoke_path).read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="od-installer-input-") as temporary:
        root, manifest = extract_verified(archive, Path(temporary) / "unpacked")
        if sha256(archive.read_bytes()) != digest:
            raise ValueError("desktop archive changed during verification")
        numeric_version = validate_manifest(manifest)
        check_smoke(smoke, digest, manifest)
        verify_notices(root, manifest)
        names = [item["path"] for item in manifest["files"]] + ["build.json", "SHA256SUMS"]
        if RESERVED.intersection(name.casefold() for name in names):
            raise ValueError("desktop archive uses an installer-owned file name")
        check_names(names)
        entries = {name: (root / name).read_bytes() for name in names}
    entries[TOOL_LICENSE] = (resources / "nsis-COPYING.txt").read_bytes()
    names = sorted(entries) + [UNINSTALLER, MARKER]
    check_names(names)
    membership = {sha256(name.casefold().encode("utf-8")): "1" for name in names}
    marker = configparser.ConfigParser()
    marker.optionxform = str
    marker["Install"] = {"Product": "com.oddlydownloader.app", "Target": TARGET,
                         "Build": digest, "Version": manifest["version"]}
    marker["Files"] = membership
    output = io.StringIO()
    marker.write(output, space_around_delimiters=False)
    entries[MARKER] = output.getvalue().encode("utf-16")
    (destination / "payload").mkdir()
    records = []
    for index, name in enumerate(names):
        source = f"{index:05d}.dat"
        data = entries.get(name)
        if data is not None:
            (destination / "payload" / source).write_bytes(data)
        records.append({"path": name, "source": source, "key": sha256(name.casefold().encode("utf-8")),
                        "bytes": len(data) if data is not None else None,
                        "sha256": sha256(data) if data is not None else None})
    dirs = sorted({p.as_posix() for name in names for p in relative_name(name).parents if str(p) != "."},
                  key=lambda path: (-len(relative_name(path).parts), path))
    max_path = max(len(name.encode("utf-16-le")) // 2 for name in [*names, ".od-install-" + digest])
    includes = [f'!define OD_VERSION {nsis_string(manifest["version"])}',
                f'!define OD_NUMERIC_VERSION {nsis_string(numeric_version)}',
                f'!define OD_BUILD {nsis_string(digest)}', f'!define OD_MAX_ROOT {239 - max_path}',
                f'!define OD_FILE_COUNT {len(records)}',
                f'!define OD_ESTIMATED_KIB {(sum(len(data) for data in entries.values()) + 1023) // 1024}']
    includes += ['!macro OD_LANGUAGES']
    includes += [f'!insertmacro MUI_LANGUAGE {nsis_string(language)}' for language, _ in LANGUAGES.values()]
    for locale, (_, identifier) in LANGUAGES.items():
        messages = read_messages(resources / "locales" / f"{locale}.ftl")
        for name, message in sorted(messages.items()):
            symbol = name.removeprefix("installer-").replace("-", "_").upper()
            includes.append(f'LangString OD_{symbol} ${{{identifier}}} {nsis_string(message)}')
        for key, value in {
            "ProductName": messages["installer-product-name"],
            "FileDescription": messages["installer-file-description"],
            "FileVersion": manifest["version"], "LegalCopyright": "OddlyDownloader Contributors",
        }.items():
            includes.append(f'VIAddVersionKey /LANG=${{{identifier}}} {nsis_string(key)} {nsis_string(value)}')
    includes.append('!macroend')
    # Only generated numeric payload names reach File; destination names remain quoted literals.
    includes += ['!macro OD_EXTRACT']
    for record in records:
        if record["path"] != UNINSTALLER:
            includes.append(f'  File /oname={record["source"]} "payload\\{record["source"]}"')
    uninstaller = next(item for item in records if item["path"] == UNINSTALLER)
    includes += [f'  WriteUninstaller "$PLUGINSDIR\\payload\\{uninstaller["source"]}"', '!macroend']
    for action in ["CHECK", "PUBLISH", "ROLLBACK", "CLEAN_BACKUP", "CLEAN_STAGED", "UNINSTALL"]:
        includes.append(f'!macro OD_{action}')
        ordered = reversed(list(enumerate(records))) if action == "ROLLBACK" else enumerate(records)
        for index, record in ordered:
            if action == "UNINSTALL" and record["path"] in {MARKER, UNINSTALLER}:
                continue
            name = nsis_string(record["path"].replace("/", "\\"))
            includes.append(f'  !insertmacro OD_{action}_FILE {index} {name} {nsis_string(record["source"])} {record["key"]}')
        includes.append('!macroend')
    includes += ['!macro OD_REMOVE_EMPTY_DIRECTORIES PREFIX']
    for directory in dirs:
        literal = nsis_string(directory.replace("/", "\\"))[1:-1]
        includes += [f'  StrCpy $CheckPath "$INSTDIR\\{literal}"',
                     '  Call ${PREFIX}CheckPath', '  ${IfNot} ${Errors}',
                     f'    RMDir "$INSTDIR\\{literal}"', '  ${EndIf}']
    includes.append('!macroend')
    (destination / "payload.nsh").write_text("\n".join(includes) + "\n", encoding="utf-8-sig")
    shutil.copyfile(resources / "installer.nsi", destination / "installer.nsi")
    plan = {"format_version": 1, "product": "oddlydownloader", "target": TARGET,
            "version": manifest["version"], "profile": manifest["profile"], "archive_sha256": digest,
            "payload_source_sha256": manifest["source_sha256"], "smoke_sha256": sha256(Path(smoke_path).read_bytes()),
            "files": records, "directories": dirs, "max_root_characters": 239 - max_path,
            "custom_locales": list(LANGUAGES), "installer_executed": False}
    (destination / "plan.json").write_bytes(json_bytes(plan))
    return plan


def unpack_nsis(archive, destination, descriptor):
    """Run only the pinned official compiler, extracted into a private directory."""
    archive, destination = Path(archive), Path(destination).resolve()
    if archive.stat().st_size != descriptor["bytes"] or sha256(archive.read_bytes()) != descriptor["sha256"]:
        raise ValueError("NSIS archive differs from the pinned official distribution")
    seen, total = set(), 0
    with zipfile.ZipFile(archive) as source:
        for member in source.infolist():
            name = member.filename.rstrip("/")
            relative = relative_name(name)
            if relative.parts[0] != "nsis-3.13" or name.casefold() in seen or len(seen) >= 2000:
                raise ValueError("invalid NSIS distribution member")
            seen.add(name.casefold())
            kind = stat.S_IFMT(member.external_attr >> 16)
            if kind not in {0, stat.S_IFREG, stat.S_IFDIR}:
                raise ValueError("NSIS distribution member is not a regular file or directory")
            total += member.file_size
            if total > 64 * 1024 * 1024:
                raise ValueError("NSIS distribution is too large")
            path = destination.joinpath(*relative.parts)
            if not path.resolve().is_relative_to(destination):
                raise ValueError("NSIS distribution path escapes the private directory")
            if member.is_dir():
                path.mkdir(parents=True, exist_ok=True)
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                with source.open(member) as data, path.open("xb") as output:
                    shutil.copyfileobj(data, output)
    return destination / "nsis-3.13"


def compile_installer(prepared, nsis_archive, *, resources=None):
    if os.name != "nt":
        raise ValueError("NSIS compilation requires the native Windows build host")
    prepared = Path(prepared).resolve()
    resources = resources or ROOT / "packaging/windows"
    descriptor = json.loads((resources / "nsis.json").read_text(encoding="utf-8"))
    expected = prepared / "oddlydownloader-nsis.exe"
    if expected.exists() or (prepared / "makensis.log").exists():
        raise FileExistsError("installer compile evidence already exists")
    with tempfile.TemporaryDirectory(prefix="od-nsis-", dir=prepared) as temporary:
        tool = unpack_nsis(nsis_archive, Path(temporary), descriptor)
        if (tool / "COPYING").read_bytes() != (resources / "nsis-COPYING.txt").read_bytes():
            raise ValueError("bundled NSIS license differs from the pinned distribution")
        compiler = tool / "makensis.exe"
        options = {"cwd": prepared, "stdin": subprocess.DEVNULL, "stderr": subprocess.STDOUT,
                   "creationflags": subprocess.CREATE_NO_WINDOW}
        version = subprocess.run([str(compiler), "/NOCONFIG", "/VERSION"], stdout=subprocess.PIPE,
                                 timeout=30, check=True, **options).stdout.decode("utf-8").strip()
        if version != "v3.13":
            raise ValueError("unexpected NSIS compiler version")
        with (prepared / "makensis.log").open("xb") as log:
            subprocess.run([str(compiler), "/NOCONFIG", "/WX", "/V3", "installer.nsi"],
                           stdout=log, timeout=300, check=True, **options)
    content = expected.read_bytes()
    if content[:2] != b"MZ" or b'level="asInvoker"' not in content:
        raise ValueError("installer is missing the current-user execution manifest")
    return {"nsis": version, "nsis_archive_sha256": descriptor["sha256"],
            "sha256": sha256(content), "bytes": len(content), "compressor": "zlib",
            "installer_executed": False, "authenticode_signed": False}
