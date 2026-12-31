#!/usr/bin/env python3
"""Tests for decode_nv_drm.py: python3 -m unittest tools/ioctl_capture/test_decode_nv_drm.py"""
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import decode_nv_drm as dec  # noqa: E402

# Recorded from plasmashell on the stock 620 driver: SEMSURF_FENCE_CREATE and a
# SYNCOBJ_TIMELINE_WAIT that failed with ETIME.
REAL_CREATE = {"seq": 507, "tid": 64278, "dur_ns": 10610, "dev": "/dev/dri/renderD128", "request": "0xc0186455", "nr": "0x55", "rc": 0, "errno": 0, "in": "010000000000000005000000000000000000000000000000", "out": "010000000000000005000000000000002f00000000000000"}
REAL_TL_WAIT = {"seq": 512, "tid": 64278, "dur_ns": 3039, "dev": "/dev/dri/renderD128", "request": "0xc03064ca", "nr": "0xca", "rc": -1, "errno": 62, "in": "600990ccfe7f0000500990ccfe7f00000000000000000000010000000400000000000000000000000000000000000000", "out": "600990ccfe7f0000500990ccfe7f00000000000000000000010000000400000000000000000000000000000000000000"}
# Synthetic 620 ioctls (none in the recorded plasmashell/kwin captures).
EXPORT = {"seq": 1, "tid": 9, "dur_ns": 5, "request": "0xc018645d", "rc": 0, "errno": 0, "in": "02000000070000000a000000000000000300000000000000", "out": "02000000070000000a000000000000000300000000000000"}
GET_SYNCFD = {"seq": 2, "tid": 9, "dur_ns": 5, "request": "0xc010645e", "rc": 0, "errno": 0, "in": "07000000000000000300000000000000", "out": "070000000c0000000300000000000000"}
# The 620 ioctls are named only once nvidia_rs_drm.c implements them (or the stock 620 header is installed).
HAVE_620 = bool(dec.abi.DRM_IOCTL_SPECS_620)
RM_CTRL = {"seq": 0, "tid": 9, "dur_ns": 5, "request": "0xc020462a", "rc": 0, "errno": 0, "in": "", "out": ""}


class DecodeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.layout = dec.load_layout()

    def test_damaged_cache_is_rebuilt(self):
        with tempfile.TemporaryDirectory() as d, unittest.mock.patch.object(dec, "CACHE", Path(d) / "layout.json"):
            dec.CACHE.write_text('{"key": "trunc')
            self.assertEqual(dec.load_layout(), self.layout)
            self.assertEqual(json.loads(dec.CACHE.read_text()), self.layout)
            self.assertEqual([p.name for p in Path(d).iterdir()], ["layout.json"])
            key = self.layout["key"]
            for payload in ("[]", "null", json.dumps({"key": key, "core": self.layout["core"]})):
                dec.CACHE.write_text(payload)
                self.assertEqual(dec.load_layout(), self.layout)
                self.assertEqual(json.loads(dec.CACHE.read_text()), self.layout)
                self.assertEqual([p.name for p in Path(d).iterdir()], ["layout.json"])

    def test_cache_mode_follows_umask(self):
        with tempfile.TemporaryDirectory() as d, unittest.mock.patch.object(dec, "CACHE", Path(d) / "layout.json"):
            old = os.umask(0o027)
            try:
                dec.load_layout()
            finally:
                os.umask(old)
            self.assertEqual(dec.CACHE.stat().st_mode & 0o777, 0o640)

    def test_unwritable_cache_still_returns_layout(self):
        with tempfile.TemporaryDirectory() as d, unittest.mock.patch.object(dec, "CACHE", Path(d) / "layout.json"):
            err = io.StringIO()
            with unittest.mock.patch.object(dec.tempfile, "mkstemp", side_effect=OSError("denied")):
                with contextlib.redirect_stderr(err):
                    got = dec.load_layout()
            self.assertEqual(got, self.layout)
            self.assertIn("could not write DRM layout cache", err.getvalue())
            self.assertFalse(dec.CACHE.exists())

    def test_real_semsurf_fence_create(self):
        d = dec.decode(REAL_CREATE, self.layout)
        self.assertEqual(d["name"], "NVIDIA_SEMSURF_FENCE_CREATE")
        self.assertEqual(d["fields"], {"fence_context_handle": "0x1", "timeout_value_ms": "0", "wait_value": "5", "fd": "0->47"})

    def test_real_timeline_wait_error(self):
        d = dec.decode(REAL_TL_WAIT, self.layout)
        self.assertEqual((d["name"], d["rc"], d["errno"]), ("SYNCOBJ_TIMELINE_WAIT", -1, 62))
        self.assertEqual(d["fields"]["handles"], "0x7ffecc900960")
        self.assertEqual(d["fields"]["count_handles"], "1")
        self.assertEqual(d["fields"]["flags"], "0x4")

    @unittest.skipUnless(HAVE_620, "nvidia_rs_drm.c implements no 620-only ioctl yet")
    def test_620_export_and_syncfd(self):
        self.assertEqual(
            dec.decode(EXPORT, self.layout)["fields"],
            {"fence_context_handle": "0x2", "syncobj_handle": "0x7", "wait_value": "10", "syncobj_point": "3"},
        )
        d = dec.decode(GET_SYNCFD, self.layout)
        self.assertEqual(d["name"], "NVIDIA_SYNCOBJ_GET_SYNCFD")
        self.assertEqual(d["fields"], {"syncobj_handle": "0x7", "fd": "0->12", "syncobj_point": "3"})

    def test_size_mismatch_is_flagged(self):
        bad = dict(REAL_CREATE, request="0xc0106455")  # size 16, struct is 24
        self.assertIn("layout_mismatch", dec.decode(bad, self.layout)["fields"])

    def _run(self, *args):
        with tempfile.TemporaryDirectory() as td:
            cap = Path(td) / "cap.jsonl"
            recs = (REAL_TL_WAIT, GET_SYNCFD, RM_CTRL, EXPORT, REAL_CREATE) if HAVE_620 else (REAL_TL_WAIT, RM_CTRL, REAL_CREATE)
            cap.write_text("".join(json.dumps(r) + "\n" for r in recs))
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                dec.main([str(cap), *args])
            return buf.getvalue().splitlines()

    def test_filter_orders_by_seq_and_skips_rm(self):
        lines = self._run("--json", "--filter", "SEMSURF|SYNCOBJ")
        self.assertEqual([json.loads(l)["seq"] for l in lines], [1, 2, 507, 512] if HAVE_620 else [507, 512])
        self.assertEqual(self._run("--json", "--all", "--filter", "^F_")[0], json.dumps(
            {"seq": 0, "tid": 9, "dur_ns": 5, "dev": "?", "rc": 0, "errno": 0, "name": "F_0x2a", "fields": {}}))

    def test_summary_counts_errors(self):
        s = json.loads(self._run("--summary", "--json")[0])
        self.assertEqual(s["counts"]["SYNCOBJ_TIMELINE_WAIT"], 1)
        self.assertEqual(s["errors"], [{"name": "SYNCOBJ_TIMELINE_WAIT", "errno": 62, "count": 1}])


if __name__ == "__main__":
    unittest.main()
