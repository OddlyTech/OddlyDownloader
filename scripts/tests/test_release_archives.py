"""Archive checks use inert PE-shaped bytes and never run an executable."""

import hashlib
from pathlib import Path
import stat
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from release_support import extract_verified, json_bytes, sha256, write_archive


def pe_fixture(machine=0x8664):
    content = bytearray(128)
    content[:2] = b"MZ"
    struct.pack_into("<I", content, 0x3C, 64)
    content[64:68] = b"PE\0\0"
    struct.pack_into("<H", content, 68, machine)
    return bytes(content)


def package_entries(*, desktop=True, executables=None, cli_machine=0x8664):
    primary = "oddlydownloader.exe" if desktop else "od-cli.exe"
    entries = {primary: pe_fixture(), "README.md": b"inert archive fixture"}
    if desktop:
        entries["od-cli.exe"] = pe_fixture(cli_machine)
    manifest = {
        "format_version": 1, "product": "oddlydownloader" if desktop else "od-cli",
        "version": "0.1.0", "target": "x86_64-pc-windows-msvc", "binary": primary,
        "files": [{"path": name, "bytes": len(data), "sha256": sha256(data)}
                  for name, data in sorted(entries.items())],
    }
    if desktop:
        manifest.update(cli="od-cli.exe", executables=executables or [primary, "od-cli.exe"])
    entries["build.json"] = json_bytes(manifest)
    entries["SHA256SUMS"] = "".join(f"{sha256(data)}  {name}\n" for name, data in sorted(entries.items())).encode()
    return entries, manifest


def checksum(path):
    Path(str(path) + ".sha256").write_text(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n", encoding="utf-8")


class ReleaseArchives(unittest.TestCase):
    def test_desktop_archives_preserve_both_executables_and_are_reproducible(self):
        entries, manifest = package_entries()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for suffix in [".zip", ".tar.gz"]:
                first, second = root / ("first" + suffix), root / ("second" + suffix)
                for archive in [first, second]:
                    write_archive(archive, "product", entries, manifest["executables"])
                    checksum(archive)
                self.assertEqual(first.read_bytes(), second.read_bytes())
                extracted, observed = extract_verified(first, root / ("unpacked-" + suffix.removeprefix('.')))
                self.assertEqual(observed, manifest)
                self.assertEqual((extracted / "od-cli.exe").read_bytes(), pe_fixture())
                if suffix == ".zip":
                    with zipfile.ZipFile(first) as archive:
                        modes = {item.filename: (item.external_attr >> 16) & 0o777 for item in archive.infolist()}
                else:
                    with tarfile.open(first) as archive:
                        modes = {item.name: item.mode for item in archive}
                self.assertEqual(modes["product/oddlydownloader.exe"], 0o755)
                self.assertEqual(modes["product/od-cli.exe"], 0o755)
                self.assertEqual(modes["product/README.md"], 0o644)

    def test_legacy_cli_manifests_and_single_executable_argument_still_work(self):
        entries, manifest = package_entries(desktop=False)
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / "cli.zip"
            write_archive(archive, "cli", entries, "od-cli.exe")
            checksum(archive)
            _, observed = extract_verified(archive, Path(temporary) / "unpacked")
            self.assertEqual(observed, manifest)
            self.assertNotIn("executables", observed)

    def test_missing_duplicate_or_nonregular_executables_are_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for index, binaries in enumerate([
                ["oddlydownloader.exe", "missing.exe"],
                ["oddlydownloader.exe", "oddlydownloader.exe"],
                ["od-cli.exe"],
            ]):
                entries, _ = package_entries(executables=binaries)
                archive = root / f"bad-{index}.zip"
                write_archive(archive, "product", entries, ["oddlydownloader.exe", "od-cli.exe"])
                checksum(archive)
                with self.assertRaises(ValueError):
                    extract_verified(archive, root / f"bad-{index}")
            entries, _ = package_entries()
            mismatched, _ = package_entries(cli_machine=0xAA64)
            wrong_arch = root / "wrong-cli-architecture.zip"
            write_archive(wrong_arch, "product", mismatched, ["oddlydownloader.exe", "od-cli.exe"])
            checksum(wrong_arch)
            with self.assertRaisesRegex(ValueError, "binary does not match"):
                extract_verified(wrong_arch, root / "wrong-cli-architecture")
            archive = root / "nonregular.zip"
            with zipfile.ZipFile(archive, "w") as output:
                for name, data in entries.items():
                    item = zipfile.ZipInfo("product/" + name)
                    item.create_system = 3
                    item.external_attr = (stat.S_IFIFO | 0o644) << 16
                    output.writestr(item, data)
            checksum(archive)
            with self.assertRaises(ValueError):
                extract_verified(archive, root / "nonregular")


if __name__ == "__main__":
    unittest.main()
