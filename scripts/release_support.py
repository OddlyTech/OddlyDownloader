"""Shared helpers for CLI package creation and extracted-artifact verification."""

import gzip
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import stat
import struct
import tarfile
import zipfile


ROOT = Path(__file__).resolve().parent.parent
TARGETS = {
    "x86_64-pc-windows-msvc": ("pe", 0x8664),
    "x86_64-unknown-linux-gnu": ("elf", 62),
    "x86_64-apple-darwin": ("macho", 0x01000007),
    "aarch64-apple-darwin": ("macho", 0x0100000C),
}
LICENSE_PREFIXES = ("license", "licence", "copying", "copyright", "notice", "unlicense")


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def json_bytes(value):
    return (json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode("utf-8")


def relative_name(name):
    path = PurePosixPath(name)
    if (
        not name or "\\" in name or ":" in name or "\0" in name
        or path.is_absolute() or any(p in {".", "..", ""} for p in name.split("/"))
    ):
        raise ValueError(f"unsafe package path: {name!r}")
    return path


def inspect_binary(path, target):
    expected, machine = TARGETS[target]
    with Path(path).open("rb") as executable:
        header = executable.read(64)
        if header[:2] == b"MZ" and len(header) == 64:
            executable.seek(struct.unpack_from("<I", header, 0x3C)[0])
            coff = executable.read(6)
            actual = ("pe", struct.unpack_from("<H", coff, 4)[0]) if coff[:4] == b"PE\0\0" else None
        elif header[:6] == b"\x7fELF\x02\x01":
            actual = ("elf", struct.unpack_from("<H", header, 18)[0])
        elif header[:4] == b"\xcf\xfa\xed\xfe":
            actual = ("macho", struct.unpack_from("<I", header, 4)[0])
        else:
            actual = None
    if actual != (expected, machine):
        raise ValueError(f"binary does not match {target}: {actual}")


def package_files(directory):
    for path in sorted(Path(directory).rglob("*")):
        relative = path.relative_to(directory)
        if any(part in {"target", ".git", ".cargo-ok"} for part in relative.parts):
            continue
        if path.is_symlink():
            raise ValueError(f"source symlink is not allowed: {relative}")
        if path.is_file():
            yield relative.as_posix(), path


def supplemental_source(package, directory, additional, checksum):
    """Pin a notice to VCS metadata, or to the verified archive of an older crate."""
    revision = additional.get("revision")
    registry = additional.get("registry_sha256")
    if bool(revision) == bool(registry):
        raise ValueError("supplemental notice must select one source identity")
    label = f"{package['name']}-{package['version']}"
    if revision:
        vcs = json.loads((directory / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
        if vcs["git"]["sha1"] != revision:
            raise ValueError(f"supplemental license revision does not match {label}")
        return None
    if not (package.get("source") or "").startswith("registry+") or registry != checksum:
        raise ValueError(f"supplemental registry identity does not match {label}")
    archive = directory.parents[1].parent / "cache" / directory.parent.name / f"{label}.crate"
    if sha256(archive.read_bytes()) != registry:
        raise ValueError(f"supplemental source archive checksum does not match {label}")
    return archive


def verify_archived_notice(archive, member, data):
    """A declared notice extracted from a registry archive must match its exact member."""
    relative_name(member)
    if archive is None:
        raise ValueError("archived notice requires a verified registry source")
    with tarfile.open(archive, "r:gz") as source:
        item = source.getmember(member)
        if not item.isfile() or item.size != len(data):
            raise ValueError("supplemental archive member is not the declared regular file")
        with source.extractfile(item) as content:
            if content.read(len(data) + 1) != data:
                raise ValueError("supplemental notice differs from its registry archive member")


def dependency_materials(metadata, compiled):
    """Use Cargo's actual compiler artifacts, including build-time dependencies."""
    packages = {package["id"]: package for package in metadata["packages"]}
    supplement = json.loads((ROOT / "licenses/supplemental.json").read_text(encoding="utf-8"))
    supplements = {name: group for group in supplement["groups"] for name in group["packages"]}
    import tomllib
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    checksums = {
        (package["name"], package["version"], package.get("source")): package.get("checksum")
        for package in lock["package"]
    }
    entries = {}
    records = []
    for package_id in sorted(compiled, key=lambda key: (packages[key]["name"], packages[key]["version"])):
        package = packages[package_id]
        directory = Path(package["manifest_path"]).parent.resolve()
        name, version = package["name"], package["version"]
        label = f"{name}-{version}"
        if directory.is_relative_to(ROOT / "crates"):
            continue
        license_expression = package["license"]
        if not license_expression and not package["license_file"]:
            raise ValueError(f"dependency has no declared license: {label}")
        licenses = []
        for relative, path in package_files(directory):
            if path.name.lower().startswith(LICENSE_PREFIXES) or str(path) == package["license_file"]:
                destination = f"licenses/{label}/{relative}"
                entries[destination] = path.read_bytes()
                licenses.append(destination)
        additional = supplements.get(f"{name}@{version}")
        if additional is not None:
            archive = supplemental_source(
                package, directory, additional, checksums.get((name, version, package["source"]))
            )
            for source in additional["files"]:
                path = ROOT / "licenses" / relative_name(source["file"])
                data = path.read_bytes()
                if sha256(data) != source["sha256"]:
                    raise ValueError(f"supplemental license digest does not match: {source['file']}")
                if "archive_member" in source:
                    verify_archived_notice(archive, source["archive_member"], data)
                destination = f"licenses/{label}/{path.name}"
                entries[destination] = data
                licenses.append(destination)
            if additional.get("include_apache_text"):
                destination = f"licenses/{label}/LICENSE-APACHE-2.0"
                entries[destination] = (ROOT / "LICENSE-APACHE").read_bytes()
                licenses.append(destination)
        if not licenses:
            raise ValueError(f"no original license/notice found: {label}")
        record = {
            "name": name, "version": version, "license": license_expression,
            "repository": package["repository"], "licenses": sorted(set(licenses)),
            "features": sorted(compiled[package_id]["features"]),
            "compiler_roles": sorted(compiled[package_id]["roles"]),
        }
        if additional is not None:
            record["supplemental_licenses"] = [
                {"file": f"licenses/{label}/{Path(item['file']).name}", "source": item["source"], "sha256": item["sha256"],
                 **({"archive_member": item["archive_member"]} if "archive_member" in item else {})}
                for item in additional["files"]
            ]
            if additional.get("note"):
                record["supplemental_note"] = additional["note"]
            if additional.get("selected_license"):
                record["selected_license"] = additional["selected_license"]
        if directory.is_relative_to(ROOT / "vendor"):
            if name not in {"suppaftp", "librqbit-utp"}:
                raise ValueError(f"review source distribution for the new patch: {label}")
            record["source"] = directory.relative_to(ROOT).as_posix()
            for relative, path in package_files(directory):
                entries[f"{record['source']}/{relative}"] = path.read_bytes()
            patch = "suppaftp-tunnels.patch" if name == "suppaftp" else "librqbit-utp-ringbuf.patch"
            entries[f"patches/{patch}"] = (ROOT / "patches" / patch).read_bytes()
            entries["vendor/README.md"] = (ROOT / "vendor/README.md").read_bytes()
            record["modified"] = True
        elif package["source"] and package["source"].startswith("registry+"):
            checksum = checksums[(name, version, package["source"])]
            if not checksum:
                raise ValueError(f"missing registry checksum: {label}")
            record.update(
                source=f"https://static.crates.io/crates/{name}/{label}.crate",
                registry_sha256=checksum, modified=False,
            )
            if "MPL-2.0" in (license_expression or ""):
                archive = directory.parents[1].parent / "cache" / directory.parent.name / f"{label}.crate"
                data = archive.read_bytes()
                if sha256(data) != checksum:
                    raise ValueError(f"MPL source archive checksum does not match: {label}")
                record["bundled_source"] = f"sources/{label}.crate"
                entries[record["bundled_source"]] = data
        else:
            raise ValueError(f"unsupported dependency source: {label}")
        records.append(record)
    return entries, records


def write_archive(path, root_name, entries, executable):
    """Stable metadata makes packaging the same input files reproducible."""
    executables = {executable} if isinstance(executable, str) else set(executable)
    if not executables or not executables.issubset(entries):
        raise ValueError("archive executable list is missing or refers to absent files")
    relative_name(root_name)
    for name in entries:
        relative_name(name)
    with Path(path).open("xb") as output:
        if str(path).endswith(".zip"):
            with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
                for name, data in sorted(entries.items()):
                    item = zipfile.ZipInfo(f"{root_name}/{name}", date_time=(1980, 1, 1, 0, 0, 0))
                    item.create_system = 3
                    item.external_attr = (stat.S_IFREG | (0o755 if name in executables else 0o644)) << 16
                    item.compress_type = zipfile.ZIP_DEFLATED
                    archive.writestr(item, data)
        else:
            with gzip.GzipFile(fileobj=output, mode="wb", filename="", mtime=0) as compressed:
                with tarfile.open(fileobj=compressed, mode="w") as archive:
                    for name, data in sorted(entries.items()):
                        item = tarfile.TarInfo(f"{root_name}/{name}")
                        item.size = len(data)
                        item.mode = 0o755 if name in executables else 0o644
                        item.mtime = 0
                        archive.addfile(item, io.BytesIO(data))
        output.flush()
        os.fsync(output.fileno())


def extract_verified(path, directory):
    """Extract only bounded regular files, then check the complete manifest."""
    path, directory = Path(path), Path(directory)
    if path.stat().st_size > 512 * 1024 * 1024:
        raise ValueError("compressed package is too large")
    checksum, name = Path(str(path) + ".sha256").read_text(encoding="utf-8").strip().split("  ", 1)
    if name != path.name or sha256(path.read_bytes()) != checksum:
        raise ValueError("archive SHA-256 does not match")
    seen = set()
    total = 0
    roots = set()

    def write(name, size, source, mode):
        nonlocal total
        relative = relative_name(name)
        if name in seen or len(seen) >= 20_000 or size < 0 or size > 512 * 1024 * 1024:
            raise ValueError("invalid or duplicate archive member")
        total += size
        if total > 1024 * 1024 * 1024:
            raise ValueError("uncompressed package is too large")
        seen.add(name)
        roots.add(relative.parts[0])
        destination = directory.joinpath(*relative.parts)
        destination.parent.mkdir(parents=True, exist_ok=True)
        with destination.open("xb") as output:
            remaining = size
            while remaining:
                data = source.read(min(remaining, 1024 * 1024))
                if not data:
                    raise ValueError("truncated archive member")
                output.write(data)
                remaining -= len(data)
        destination.chmod(0o755 if mode & 0o111 else 0o644)

    if str(path).endswith(".zip"):
        with zipfile.ZipFile(path) as archive:
            for member in archive.infolist():
                mode = member.external_attr >> 16
                if member.is_dir() or stat.S_IFMT(mode) not in {0, stat.S_IFREG}:
                    raise ValueError("package must contain only regular files")
                with archive.open(member) as source:
                    write(member.filename, member.file_size, source, mode)
    else:
        with tarfile.open(path, "r:gz") as archive:
            for member in archive:
                if not member.isfile():
                    raise ValueError("package must contain only regular files")
                with archive.extractfile(member) as source:
                    write(member.name, member.size, source, member.mode)
    if len(roots) != 1:
        raise ValueError("package must have one top-level directory")
    root = directory / roots.pop()
    manifest = json.loads((root / "build.json").read_text(encoding="utf-8"))
    expected = set()
    for item in manifest["files"]:
        relative_name(item["path"])
        if item["path"] in expected:
            raise ValueError("duplicate manifest path")
        expected.add(item["path"])
        data = (root / item["path"]).read_bytes()
        if len(data) != item["bytes"] or sha256(data) != item["sha256"]:
            raise ValueError(f"package file checksum does not match: {item['path']}")
    actual = {name.removeprefix(root.name + "/") for name in seen}
    if actual != expected | {"build.json", "SHA256SUMS"}:
        raise ValueError("archive member list differs from the build manifest")
    checksummed = set()
    for line in (root / "SHA256SUMS").read_text(encoding="utf-8").splitlines():
        digest, name = line.split("  ", 1)
        relative_name(name)
        if name in checksummed or sha256((root / name).read_bytes()) != digest:
            raise ValueError("package SHA256SUMS does not match")
        checksummed.add(name)
    if checksummed != expected | {"build.json"}:
        raise ValueError("package SHA256SUMS is incomplete")
    executables = manifest.get("executables", [manifest["binary"]])
    if (not isinstance(executables, list) or not 1 <= len(executables) <= 3
            or not all(isinstance(name, str) for name in executables)
            or len(set(executables)) != len(executables)
            or manifest["binary"] not in executables
            or not set(executables).issubset(expected)):
        raise ValueError("invalid executable list in the package manifest")
    for name in executables:
        inspect_binary(root / relative_name(name), manifest["target"])
    return root, manifest
