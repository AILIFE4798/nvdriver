#!/usr/bin/env python3
"""Offline tests for the RPC section of the driver-profile report: a review decision is bound to the numbers and
layouts the item was raised on, not only to its text."""
import copy
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import driver_profile as profile


def rpc(functions=None, structure_fields=None):
    fields = structure_fields if structure_fields is not None else [
        {"name": "a", "offset": 0, "size": 4, "count": 1}]
    return {"functions": dict(functions if functions is not None else {"ALLOC_ROOT": 2, "NUM_FUNCTIONS": 3}),
            "events": {"RC_TRIGGERED": 0x1004},
            "dispatch": [{"event": "RC_TRIGGERED", "handler": "_kgspRpcRCTriggered", "structure": "rpc_rc_v17_02",
                          "body_sha256": "h"}],
            "layouts": {"rpc_rc_v17_02": {"bytes": 4 * len(fields) or 4, "align": 4, "fields": fields}},
            "sent": {}, "boot": {}}


class RpcItems(unittest.TestCase):
    def items(self, old, new, base="1"):
        data = {("2", "rpc.json"): new, (base, "rpc.json"): old}
        with mock.patch.object(profile, "load", lambda v, n: data[(v, n)]), \
                mock.patch.object(profile, "gsp_event_lists", lambda: None), \
                mock.patch.object(profile, "fixed_functions", lambda: {"ALLOC_ROOT"}):
            return {i["id"]: i for i in profile.rpc_items("2", base)}

    def test_a_removed_fixed_function_is_bound_to_the_numbers_compared(self):
        old, new = rpc(), rpc({"NUM_FUNCTIONS": 3})
        first = self.items(old, new)["rpc:functions:ALLOC_ROOT"]
        self.assertTrue(first["blocking"])
        self.assertIn("removed", first["text"])
        # the same text on another old number or another base is other evidence
        renumbered = self.items(rpc({"ALLOC_ROOT": 5, "NUM_FUNCTIONS": 6}), new)["rpc:functions:ALLOC_ROOT"]
        self.assertEqual(first["text"], renumbered["text"])
        self.assertNotEqual(first["evidence"], renumbered["evidence"])
        other_base = self.items(old, new, base="0")["rpc:functions:ALLOC_ROOT"]
        self.assertNotEqual(first["evidence"], other_base["evidence"])

    def test_an_unchanged_handler_with_a_changed_layout_is_an_item(self):
        old = rpc()
        new = rpc(structure_fields=[{"name": "a", "offset": 0, "size": 4, "count": 1},
                                    {"name": "b", "offset": 4, "size": 4, "count": 1}])
        items = self.items(old, new)
        self.assertIn("rpc:dispatch:RC_TRIGGERED", items)
        self.assertIn("layout changed", items["rpc:dispatch:RC_TRIGGERED"]["text"])
        self.assertTrue(items["rpc:dispatch:RC_TRIGGERED"]["blocking"])
        self.assertNotIn("rpc:dispatch:RC_TRIGGERED", self.items(old, copy.deepcopy(old)))

    def test_a_handler_decision_is_bound_to_the_layout_it_reads(self):
        old = rpc()
        changed = copy.deepcopy(old)
        changed["dispatch"][0]["body_sha256"] = "h2"
        moved = copy.deepcopy(changed)
        moved["layouts"]["rpc_rc_v17_02"]["fields"][0]["offset"] = 4
        a = self.items(old, changed)["rpc:dispatch:RC_TRIGGERED"]
        b = self.items(old, moved)["rpc:dispatch:RC_TRIGGERED"]
        self.assertEqual(a["text"], b["text"])
        self.assertNotEqual(a["evidence"], b["evidence"])


if __name__ == "__main__":
    unittest.main()
