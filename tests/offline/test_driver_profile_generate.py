#!/usr/bin/env python3
"""Offline tests of two `tools/driver_profile.py generate` decisions: which rendered tables alias an older release's,
and that analysis/r580_fw_heap.json is what `r580-heap` extracts from 580.178.04.

The r580-heap test needs `NV_RS_OGKM_580` (a 580.178.04 open-gpu-kernel-modules checkout); unset, it is skipped.
"""
import contextlib
import io
import json
import os
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import driver_profile as profile  # noqa: E402
import gmc_facts  # noqa: E402

BODY = "pub static KEYS: &[u32] = &[\n    1,\n    2,\n];\n"


def rendered(version, body=BODY):
    return profile.GENERATED.format(version) + "\n//! digest of the release's RM object\n\n" + body


def aliases(files):
    with contextlib.redirect_stdout(io.StringIO()):
        return profile.alias_equal_tables(files)


class AliasTests(unittest.TestCase):
    def test_equal_tables_alias_the_oldest_owner(self):
        out = aliases([("1.0", "keys", rendered("1.0")), ("2.0", "keys", rendered("2.0")),
                       ("3.0", "keys", rendered("3.0"))])
        self.assertEqual(out[("1.0", "keys")], rendered("1.0"))
        for v in ("2.0", "3.0"):  # both resolve to the original owner, not to each other
            self.assertIn("pub use crate::profile::v1_0::keys::{KEYS};", out[(v, "keys")])

    def test_one_row_difference_is_not_aliased(self):
        near = BODY.replace("    2,\n", "    3,\n")
        out = aliases([("1.0", "keys", rendered("1.0")), ("2.0", "keys", rendered("2.0", near))])
        self.assertEqual(out[("2.0", "keys")], rendered("2.0", near))

    def test_equal_text_of_another_kind_is_not_aliased(self):
        out = aliases([("1.0", "keys", rendered("1.0")), ("2.0", "tables", rendered("2.0"))])
        self.assertEqual(out[("2.0", "tables")], rendered("2.0"))


class R580HeapTests(unittest.TestCase):
    def test_checked_in_json_is_the_extraction(self):
        root = os.environ.get("NV_RS_OGKM_580")
        if not root:
            self.skipTest("NV_RS_OGKM_580 not set (path to an ogkm-580.178.04 checkout)")
        heap = gmc_facts.fw_heap(gmc_facts.checkout_release(root, "NV_RS_OGKM_580", "580.178.04"))
        self.assertEqual(json.loads(profile.R580_FW_HEAP_JSON.read_text())["fw_heap"], heap)


if __name__ == "__main__":
    unittest.main()
