# SPDX-License-Identifier: MIT
"""Tests for tools/vbios_clock_offset_range.py on a synthetic image; no NVIDIA data."""

import contextlib
import io
import struct
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import vbios_clock_offset_range as v  # noqa: E402

LEGACY = 0x800
TABLE = 0x400


def image(size, magic, sig, code, last):
    b = bytearray(size)
    b[:2] = magic
    struct.pack_into("<H", b, 0x18, 0x40)
    b[0x40:0x44] = sig
    struct.pack_into("<H", b, 0x50, size // 512)
    struct.pack_into("<H", b, 0x4A, 0x18)
    b[0x54], b[0x55] = code, 0x80 if last else 0
    return b


def efi(size):
    """The last image for the PCI specification; its NVIDIA extension says that more follow."""
    b = image(size, b"\x55\xaa", b"PCIR", 3, True)
    b[0x60:0x64] = b"NPDE"
    struct.pack_into("<HH", b, 0x64, 0x100, 0xB)
    struct.pack_into("<H", b, 0x68, size // 512)
    return b


def rom():
    b = image(LEGACY, b"\x55\xaa", b"PCIR", 0, False)
    b[0x100:0x10C] = b"\xff\xb8BIT\0\x00\x01\x0c\x06\x01\x00"
    struct.pack_into("<BBHH", b, 0x10C, 0x43, 2, 28, 0x200)
    struct.pack_into("<I", b, 0x208, TABLE)
    b[TABLE : TABLE + 9] = v.HEADER
    b[-1] = -sum(b) & 0xFF
    # A second bank follows the chain, as on a real board.
    return bytes(b + efi(0x200) + image(0x400, b"VN", b"NPDS", 0xE0, True) + b"\xaa" * 0x200)


class ClockOffsetRange(unittest.TestCase):
    def test_only_the_range_and_the_checksum_change(self):
        old = rom()
        self.assertEqual(v.ranges(old), {"gpc": (0, 0), "mem": (0, 0)})
        new = v.widen(old, {"mem": (-1000, 3000)})
        self.assertEqual(len(new), LEGACY + 0x200 + 0x400)
        self.assertEqual(v.ranges(new), {"gpc": (0, 0), "mem": (-1000, 3000)})
        self.assertEqual(sum(new[:LEGACY]) & 0xFF, 0)
        at = TABLE + 9 + 2 * 11 + 3
        changed = {i for i, b in enumerate(new) if b != old[i]}
        self.assertLessEqual(changed, {at, at + 1, at + 2, at + 3, LEGACY - 1})

    def test_unknown_or_damaged_images_are_refused(self):
        def edit(at, value):
            b = bytearray(rom())
            b[at] ^= value
            return bytes(b)

        for bad in (b"", rom()[:0x700], rom()[:0xB00], edit(TABLE, 1), edit(0x10D, 1), edit(0x300, 1), edit(0x102, 1)):
            with self.assertRaises(v.RomError):
                v.widen(bad, {"mem": (-1000, 3000)})

    def test_unusual_headers_are_refused_with_a_clear_error(self):
        def with_word(at, value):
            b = bytearray(rom())
            struct.pack_into("<H", b, at, value)
            b[LEGACY - 1] = (b[LEGACY - 1] - sum(b[:LEGACY])) & 0xFF
            return bytes(b)

        ok = with_word(0x10E, 24)
        self.assertEqual(v.ranges(ok)["mem"], (0, 0))
        for name, bad in {
            "token payload": with_word(0x10E, 23),
            "token size": with_word(0x108, 0x080C),
            "NPDE revision": with_word(LEGACY + 0x64, 0x102),
            "NPDE length": with_word(LEGACY + 0x66, 0xA),
            "NPDE beyond the image": with_word(LEGACY + 0x66, 0xFFFF),
            "PCIR length": with_word(0x4A, 0x15),
            "PCIR beyond the image": with_word(0x4A, LEGACY - 0x40 + 1),
            "PCIR beyond the file": with_word(0x4A, 0xFFFF),
        }.items():
            with self.subTest(name), self.assertRaises(v.RomError):
                v.widen(bad, {"mem": (-1000, 3000)})
        # The PCI structure starts inside the file but ends outside it.
        cut = bytearray(0x200)
        cut[:2] = b"\x55\xaa"
        struct.pack_into("<H", cut, 0x18, 0x1ED)
        cut[0x1ED:0x1F1] = b"PCIR"
        cut[0x1FD] = 1
        with self.assertRaises(v.RomError):
            v.images(bytes(cut))

    def test_a_token_payload_beyond_the_image_chain_is_refused(self):
        end = LEGACY + 0x200 + 0x400

        def with_payload(at):
            b = bytearray(rom())
            struct.pack_into("<HH", b, 0x10E, 24, at)
            struct.pack_into("<I", b, at + 8, TABLE)
            b[LEGACY - 1] = (b[LEGACY - 1] - sum(b[:LEGACY])) & 0xFF
            return bytes(b)

        v.widen(with_payload(end - 24), {"mem": (-1000, 3000)})
        # The first bad payload still ends inside the file, in the second bank; the other one ends with the file.
        for bad in (with_payload(end - 23), with_payload(end - 12)[:end]):
            with self.assertRaises(v.RomError):
                v.widen(bad, {"mem": (-1000, 3000)})

    def test_a_range_without_zero_is_refused(self):
        for bad in ((100, 3000), (-1000, -1), (0, 40000)):
            with self.assertRaises(v.RomError):
                v.widen(rom(), {"mem": bad})

    def test_the_command_does_not_overwrite_a_file(self):
        with tempfile.TemporaryDirectory() as d:
            src, out = Path(d, "in.rom"), Path(d, "out.bin")
            src.write_bytes(rom())
            args = [str(src), str(out), "--mem", "-1000", "3000"]
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(v.main(args), 0)
                self.assertEqual(v.main(args), 1)
            self.assertEqual(src.read_bytes(), rom())


if __name__ == "__main__":
    unittest.main()
