"""Provenance checks must reject changed revisions, archives and notice contents."""

import io
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from release_support import sha256, supplemental_source, verify_archived_notice


class SupplementalNotices(unittest.TestCase):
    def test_source_revision_must_match_and_identity_is_unambiguous(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / ".cargo_vcs_info.json").write_text('{"git":{"sha1":"original"}}', encoding="utf-8")
            package = {"name": "fixture", "version": "1.0.0", "source": "registry+fixture"}
            self.assertIsNone(supplemental_source(package, directory, {"revision": "original"}, None))
            for additional in [{}, {"revision": "changed"}, {"revision": "original", "registry_sha256": "digest"}]:
                with self.assertRaises(ValueError):
                    supplemental_source(package, directory, additional, None)

    def test_older_crate_requires_both_locked_and_actual_archive_checksums(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            directory = root / "src/fixture-registry/fixture-1.0.0"
            directory.mkdir(parents=True)
            archive = root / "cache/fixture-registry/fixture-1.0.0.crate"
            archive.parent.mkdir(parents=True)
            archive.write_bytes(b"locked archive fixture")
            digest = sha256(archive.read_bytes())
            additional = {"registry_sha256": digest}
            package = {"name": "fixture", "version": "1.0.0", "source": "registry+fixture"}
            self.assertEqual(supplemental_source(package, directory, additional, digest), archive)
            with self.assertRaises(ValueError):
                supplemental_source(package, directory, additional, "another lock checksum")
            with self.assertRaises(ValueError):
                supplemental_source({**package, "source": None}, directory, additional, digest)
            archive.write_bytes(b"changed archive")
            with self.assertRaises(ValueError):
                supplemental_source(package, directory, additional, digest)

    def test_declared_notice_must_match_a_regular_archive_member(self):
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / "fixture.crate"
            data = b"original license and author declaration"
            member = "fixture-1.0.0/README.md"
            with tarfile.open(archive, "w:gz") as output:
                item = tarfile.TarInfo(member)
                item.size = len(data)
                output.addfile(item, io.BytesIO(data))
                link = tarfile.TarInfo("fixture-1.0.0/link")
                link.type = tarfile.SYMTYPE
                link.linkname = member
                output.addfile(link)
            verify_archived_notice(archive, member, data)
            for candidate, content in [(member, b"X" + data[1:]), ("../README.md", data), ("fixture-1.0.0/link", data)]:
                with self.assertRaises(ValueError):
                    verify_archived_notice(archive, candidate, content)
            with self.assertRaises(ValueError):
                verify_archived_notice(None, member, data)


if __name__ == "__main__":
    unittest.main()
