"""Installer generation uses inert binaries, private directories and no system writes."""

import configparser
import copy
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from release_support import json_bytes, sha256, write_archive
from windows_installer import (
    LANGUAGES, MARKER, MESSAGES, SMOKE_STEPS, TARGET, TOOL_LICENSE, UNINSTALLER,
    check_names, check_smoke, nsis_string, prepare, read_messages, unpack_nsis,
    validate_manifest, windows_name,
)


def fixture(directory, *, extra=None, mutate=None):
    import struct
    binary = bytearray(128)
    binary[:2] = b"MZ"
    struct.pack_into("<I", binary, 0x3C, 64)
    binary[64:68] = b"PE\0\0"
    struct.pack_into("<H", binary, 68, 0x8664)
    entries = {
        "oddlydownloader.exe": bytes(binary), "od-cli.exe": bytes(binary),
        "LICENSE-MIT": b"fixture license", "LICENSE-APACHE": b"fixture license",
        "README.md": b"fixture user guide", "CLI.md": b"fixture command-line guide",
        "THIRD-PARTY.md": b"fixture dependency notices", "licenses/fixture/LICENSE": b"fixture notice",
        "THIRD-PARTY.json": json_bytes({"target": TARGET, "packages": [
            {"name": "fixture", "version": "1.0.0", "licenses": ["licenses/fixture/LICENSE"]},
        ]}), **(extra or {}),
    }
    manifest = {
        "format_version": 1, "product": "oddlydownloader", "version": "0.1.0",
        "target": TARGET, "profile": "dev", "binary": "oddlydownloader.exe", "cli": "od-cli.exe",
        "executables": ["od-cli.exe", "oddlydownloader.exe"], "dependencies": 1,
        "source_sha256": "1" * 64, "lock_sha256": "2" * 64,
    }
    if mutate:
        mutate(entries, manifest)
    manifest["files"] = [{"path": name, "bytes": len(data), "sha256": sha256(data)} for name, data in sorted(entries.items())]
    entries["build.json"] = json_bytes(manifest)
    entries["SHA256SUMS"] = "".join(f"{sha256(data)}  {name}\n" for name, data in sorted(entries.items())).encode()
    archive = directory / "desktop.zip"
    write_archive(archive, "desktop", entries, manifest["executables"])
    digest = sha256(archive.read_bytes())
    Path(str(archive) + ".sha256").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
    steps = [{"name": name} for name in sorted(SMOKE_STEPS)]
    for step in steps:
        if step["name"] == "executable_version":
            step["version"] = "od-cli " + manifest["version"]
        elif step["name"] == "desktop_executable_version":
            step["version"] = "oddlydownloader " + manifest["version"]
    smoke = {"status": "passed", "archive_sha256": digest, "product": "oddlydownloader",
             "target": TARGET, "version": manifest["version"], "steps": steps}
    smoke_path = directory / "smoke.json"
    smoke_path.write_bytes(json_bytes(smoke))
    return archive, smoke_path, manifest, entries, smoke


class WindowsInstaller(unittest.TestCase):
    def setUp(self):
        # The same tests also run from the independent preparation draft.
        self.resources = Path(__file__).resolve().parents[2] / "packaging/windows"

    def test_verified_payload_is_exact_and_does_not_execute_programs(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive, smoke_path, _, entries, _ = fixture(directory, extra={"docs/$INSTDIR-说明.txt": b"literal path"})
            output = directory / "prepared"
            with patch("windows_installer.subprocess.run", side_effect=AssertionError("preparation must not execute code")):
                plan = prepare(archive, smoke_path, output, resources=self.resources)
            self.assertFalse(plan["installer_executed"])
            self.assertEqual(set(LANGUAGES), set(plan["custom_locales"]))
            self.assertEqual({item["path"] for item in plan["files"]}, set(entries) | {MARKER, UNINSTALLER, TOOL_LICENSE})
            marker = configparser.ConfigParser()
            for item in plan["files"]:
                if item["path"] == UNINSTALLER:
                    self.assertIsNone(item["sha256"])
                    self.assertFalse((output / "payload" / item["source"]).exists())
                    continue
                data = (output / "payload" / item["source"]).read_bytes()
                self.assertEqual(sha256(data), item["sha256"])
                if item["path"] in entries:
                    self.assertEqual(data, entries[item["path"]])
                elif item["path"] == MARKER:
                    marker.read_string(data.decode("utf-16"))
            self.assertEqual(marker["Install"]["Build"], sha256(archive.read_bytes()))
            for item in plan["files"]:
                self.assertEqual(marker["Files"][item["key"]], "1")
            generated = (output / "payload.nsh").read_text(encoding="utf-8-sig")
            self.assertIn('"docs\\$$INSTDIR-说明.txt"', generated)
            self.assertNotIn("RMDir /r", generated)

    def test_win32_aliases_traversal_and_unsafe_characters_are_rejected(self):
        for name in ["../other", "/root", "C:/file", "file:stream", "a\\b", "a//b", "a/./b", "NUL.txt",
                     "aux", "sub/COM1.bin", "sub/LPT².txt", "name.", "name ", "a/b?c", "a/*", 'a/"b',
                     "bad\nname", ".od-install-anything/data", "a" * 181]:
            with self.subTest(name=name), self.assertRaises(ValueError):
                windows_name(name)
        self.assertEqual(windows_name("docs/说明 $literal;=.txt").as_posix(), "docs/说明 $literal;=.txt")
        self.assertEqual(nsis_string('$name "quoted"'), '"$$name $\\"quoted$\\""')

    def test_case_collisions_and_file_directory_conflicts_are_rejected(self):
        for names in [["README.md", "readme.md"], ["data", "DATA/file"], ["a/b", "A/B/file"]]:
            with self.subTest(names=names), self.assertRaises(ValueError):
                check_names(names)
        check_names(["lib/first", "lib/second"])

    def test_failed_stale_or_incomplete_smoke_cannot_authorize_packaging(self):
        with tempfile.TemporaryDirectory() as temporary:
            archive, _, manifest, _, smoke = fixture(Path(temporary))
            digest = sha256(archive.read_bytes())
            check_smoke(smoke, digest, manifest)
            for field, value in [("status", "failed"), ("archive_sha256", "0" * 64), ("version", "0.2.0"),
                                 ("target", "x86_64-unknown-linux-gnu"), ("product", "od-cli"), ("steps", [])]:
                with self.subTest(field=field), self.assertRaises(ValueError):
                    check_smoke({**smoke, field: value}, digest, manifest)
            changed = copy.deepcopy(smoke)
            changed["steps"].append(changed["steps"][0])
            with self.assertRaises(ValueError):
                check_smoke(changed, digest, manifest)
            changed = copy.deepcopy(smoke)
            next(item for item in changed["steps"] if item["name"] == "desktop_executable_version")["version"] = "oddlydownloader 9.0.0"
            with self.assertRaises(ValueError):
                check_smoke(changed, digest, manifest)

    def test_wrong_product_profile_version_or_missing_provenance_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            _, _, manifest, _, _ = fixture(Path(temporary))
            self.assertEqual(validate_manifest(manifest), "0.1.0.0")
            for field, value in [("product", "od-cli"), ("target", "aarch64-apple-darwin"), ("profile", "unknown"),
                                 ("executables", ["od-cli.exe"]), ("source_sha256", ""), ("lock_sha256", "0"),
                                 ("version", "01.0.0"), ("version", "65536.0.0"), ("version", '0.1.0\n!system attack')]:
                with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                    validate_manifest({**manifest, field: value})

    def test_missing_notices_and_installer_owned_names_are_rejected(self):
        changes = [lambda entries, _: entries.pop("LICENSE-MIT"),
                   lambda entries, _: entries.pop("licenses/fixture/LICENSE"),
                   lambda entries, _: entries.update({UNINSTALLER: b"not owned"}),
                   lambda entries, _: entries.update({MARKER: b"not owned"}),
                   lambda _, manifest: manifest.update(dependencies=2)]
        for index, change in enumerate(changes):
            with self.subTest(index=index), tempfile.TemporaryDirectory() as temporary:
                directory = Path(temporary)
                archive, smoke_path, _, _, _ = fixture(directory, mutate=change)
                with self.assertRaises(ValueError):
                    prepare(archive, smoke_path, directory / "output", resources=self.resources)

    def test_existing_output_evidence_is_preserved(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive, smoke_path, _, _, _ = fixture(directory)
            output = directory / "output"
            output.mkdir()
            sentinel = output / "evidence"
            sentinel.write_bytes(b"keep existing evidence")
            with self.assertRaises(FileExistsError):
                prepare(archive, smoke_path, output, resources=self.resources)
            self.assertEqual(sentinel.read_bytes(), b"keep existing evidence")

    def test_compiler_archive_digest_and_member_boundaries_are_checked(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            for index, name in enumerate(["nsis-3.13/../outside", "outside/file", "nsis-3.13/file:stream"]):
                archive = directory / f"tool-{index}.zip"
                with zipfile.ZipFile(archive, "w") as output:
                    output.writestr(name, b"untrusted tool fixture")
                descriptor = {"bytes": archive.stat().st_size, "sha256": sha256(archive.read_bytes())}
                with self.assertRaises(ValueError):
                    unpack_nsis(archive, directory / f"out-{index}", descriptor)
                with self.assertRaises(ValueError):
                    unpack_nsis(archive, directory / f"wrong-{index}", {**descriptor, "sha256": "0" * 64})
            self.assertFalse((directory / "outside").exists())

    def test_fluent_catalogs_are_complete_and_reject_unsupported_patterns(self):
        for locale in LANGUAGES:
            self.assertEqual(set(read_messages(self.resources / "locales" / f"{locale}.ftl")), MESSAGES)
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "messages.ftl"
            for content in ["installer-product-name = Test\n", "installer-product-name = { $unresolved }\n",
                            "installer-product-name = Test\ninstaller-product-name = Repeated\n"]:
                path.write_text(content, encoding="utf-8")
                with self.assertRaises(ValueError):
                    read_messages(path)


if __name__ == "__main__":
    unittest.main()
