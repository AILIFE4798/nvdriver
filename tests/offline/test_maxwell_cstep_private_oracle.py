#!/usr/bin/env python3
"""Synthetic, image-free tests for the private Maxwell CSTEP oracle extractor."""

import importlib.util
import pathlib
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "maxwell_cstep_private_oracle", REPO_ROOT / "tools/maxwell_cstep_private_oracle.py"
)
assert SPEC is not None and SPEC.loader is not None
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)


class ExtractTablesTests(unittest.TestCase):
    def test_zero_row_boost_v10_needs_only_four_bytes(self):
        self.assertEqual(
            oracle.extract_tables(b"x\x10\x04\x00\x00", 0, {"0x404": "0x1"}),
            (b"", b"\x10\x04\x00\x00"),
        )

    def test_zero_offsets_are_absent_after_conversion(self):
        for value in ("0x0", 0, None):
            with self.subTest(value=value):
                self.assertEqual(
                    oracle.extract_tables(b"\x10\x04\x00\x00", 0, {"0x404": value}),
                    (b"", b""),
                )
        self.assertEqual(oracle.extract_tables(b"\x10\x04\x00\x00", 0, {}), (b"", b""))

    def test_boost_v11_reads_six_byte_header(self):
        table = b"\x11\x06\x06\x00\x00\x00"
        self.assertEqual(oracle.extract_tables(b"x" + table, 0, {"0x404": "0x1"}), (b"", table))

    def test_unsupported_boost_version_is_refused_not_dropped(self):
        with self.assertRaises(SystemExit):
            oracle.extract_tables(b"x\x12\x06\x06\x00\x00\x00", 0, {"0x404": "0x1"})


if __name__ == "__main__":
    unittest.main()
