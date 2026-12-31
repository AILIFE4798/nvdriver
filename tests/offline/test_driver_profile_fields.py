#!/usr/bin/env python3
"""Offline test: a cached release whose facts.json predates a profile field is refused by the Rust step, with the
release and the field named, before the renderer reaches it; comparing releases does not need the field."""
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import driver_profile as profile  # noqa: E402


class MissingProfileFields(unittest.TestCase):
    def test_every_release_in_the_tree_has_every_field(self):
        for facts in sorted((ROOT / "analysis/driver-profiles").glob("*/facts.json")):
            with self.subTest(release=facts.parent.name):
                self.assertEqual(profile.missing_profile_fields(profile.json.loads(facts.read_text())), [])

    def test_a_release_without_a_field_is_named_with_it(self):
        fields = sorted(profile.profile_fields())
        self.assertIn("uvm_faults.prefetch_fatal", fields)
        facts = {"profile": {f: 0 for f in fields if f != "uvm_faults.prefetch_fatal"}}
        self.assertEqual(profile.missing_profile_fields(facts), ["uvm_faults.prefetch_fatal"])
        self.assertEqual(profile.missing_profile_fields({}), fields)

    def test_the_rust_step_refuses_it_and_the_comparison_does_not_need_it(self):
        version = sorted(p.parent.name for p in (ROOT / "analysis/driver-profiles").glob("*/facts.json"))[0]
        real = profile.load

        def load(v, name):
            data = real(v, name)
            if name == "facts.json" and v == version:
                data = dict(data, profile={k: x for k, x in data["profile"].items() if not k.startswith("uvm_faults.")})
            return data

        with mock.patch.object(profile, "load", load), mock.patch.object(profile, "die", side_effect=SystemExit) as die:
            # the generation is still valid: comparison and base discovery do not depend on renderer fields
            profile.check_generation(version)
            die.assert_not_called()
            with self.assertRaises(SystemExit):
                profile.generate_locked(check=True)
        message = die.call_args.args[0]
        self.assertIn(version, message)
        self.assertIn("uvm_faults.prefetch_fatal", message)
        self.assertIn("no profile was rendered", message)


if __name__ == "__main__":
    unittest.main()
