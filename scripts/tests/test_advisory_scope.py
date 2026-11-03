"""A dependency or policy update must not silently broaden the approved waiver."""

import copy
from pathlib import Path
import runpy
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
VALIDATE = runpy.run_path(str(ROOT / "scripts/check-advisory-scope.py"))["validate_scope"]


class AdvisoryScopeTests(unittest.TestCase):
    def setUp(self):
        self.policy = tomllib.loads((ROOT / "deny.toml").read_text(encoding="utf-8"))
        self.lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))

    def test_real_policy_matches_the_current_lockfile(self):
        self.assertEqual(VALIDATE(self.policy, self.lock), 7)

    def test_upgrading_or_vendoring_a_covered_package_requires_review(self):
        for changes in [{"version": "1.0.16"}, {"source": None}]:
            with self.subTest(changes=changes):
                lock = copy.deepcopy(self.lock)
                package = next(package for package in lock["package"] if package["name"] == "paste")
                package.update(changes)
                with self.assertRaisesRegex(ValueError, "only covers"):
                    VALIDATE(self.policy, lock)

    def test_new_or_duplicated_exceptions_are_rejected(self):
        for exception in [
            {"id": "RUSTSEC-2099-9999", "reason": "unreviewed"},
            self.policy["advisories"]["ignore"][0],
        ]:
            with self.subTest(exception=exception["id"]):
                policy = copy.deepcopy(self.policy)
                policy["advisories"]["ignore"].append(exception)
                with self.assertRaisesRegex(ValueError, "unapproved or duplicated"):
                    VALIDATE(policy, self.lock)

    def test_a_migrated_package_requires_removing_its_obsolete_exception(self):
        self.lock["package"] = [package for package in self.lock["package"] if package["name"] != "paste"]
        with self.assertRaisesRegex(ValueError, "unused="):
            VALIDATE(self.policy, self.lock)
        self.policy["advisories"]["ignore"] = [item for item in self.policy["advisories"]["ignore"] if item["id"] != "RUSTSEC-2024-0436"]
        self.assertEqual(VALIDATE(self.policy, self.lock), 6)

    def test_other_policy_changes_require_review(self):
        self.policy["advisories"]["yanked"] = "warn"
        with self.assertRaisesRegex(ValueError, "policy changed"):
            VALIDATE(self.policy, self.lock)


if __name__ == "__main__":
    unittest.main()
