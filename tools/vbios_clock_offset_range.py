#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Show or widen the clock offset range in a copy of a Turing VBIOS.

Works on files only and never opens a GPU. The output is an image for a driver that hands
GSP-RM a VBIOS from memory (`vbiosOverrideArgs`, 615 and newer). Do not flash it.

  vbios_clock_offset_range.py card.rom
  vbios_clock_offset_range.py card.rom out.bin --mem -1000 3000

Values are the table's own MHz. For memory, NVML shows twice as much (transfer rate), and
`clocks.mem` of nvidia-smi moves by the same MHz as the table.

Layout: BIT token 'C' version 2 holds the clocks table pointer at +8 (nvgpu `bios.h`,
`vbios_clocks_table_35`): a 9-byte header, then ten 11-byte rows. Rows 0 (GPC) and 2 (memory)
have their signed minimum and maximum MHz at +3 and +5.
"""

import argparse
import struct
import sys
from pathlib import Path

HEADER = bytes.fromhex("35090b0a03e8030000")
ROW = 11
ROWS = {"gpc": 0, "mem": 2}
GSP_LIMIT = 512 * 1024  # what GSP-RM accepts for Turing, counted from the legacy image


class RomError(ValueError):
    pass


def _u8(rom, at):
    if not 0 <= at < len(rom):
        raise RomError(f"read at {at:#x} is outside the file")
    return rom[at]


def _u16(rom, at):
    return _u8(rom, at) | _u8(rom, at + 1) << 8


def _u32(rom, at):
    return _u16(rom, at) | _u16(rom, at + 2) << 16


def images(rom):
    """Returns (start, length, code type) of each image in the first chain."""
    out, at = [], 0
    while True:
        if rom[at : at + 2] not in (b"\x55\xaa", b"VN"):
            raise RomError(f"no image at {at:#x}")
        pcir = at + _u16(rom, at + 0x18)
        if rom[pcir : pcir + 4] not in (b"PCIR", b"NPDS"):
            raise RomError(f"no PCI data structure for the image at {at:#x}")
        size = _u16(rom, pcir + 0x10) * 512
        if size == 0 or at + size > len(rom):
            raise RomError(f"the image at {at:#x} is cut off")
        length = _u16(rom, pcir + 0xA)
        if length < 0x16 or pcir + length > at + size:
            raise RomError(f"the PCI data structure does not fit in the image at {at:#x}")
        code, last = _u8(rom, pcir + 0x14), _u8(rom, pcir + 0x15)
        # NVIDIA's extension (NPDE) overrides the PCI "last image" bit: private images follow the EFI one.
        ext = (pcir + length + 15) & ~15
        if rom[ext : ext + 4] == b"NPDE":
            if _u16(rom, ext + 4) not in (0x100, 0x101) or _u16(rom, ext + 6) < 0xB:
                raise RomError(f"unknown NPDE header in the image at {at:#x}")
            if ext + _u16(rom, ext + 6) > at + size:
                raise RomError(f"the NPDE header does not fit in the image at {at:#x}")
            size, last = _u16(rom, ext + 8) * 512, _u8(rom, ext + 0xA)
            if size == 0 or at + size > len(rom):
                raise RomError(f"the image at {at:#x} is cut off")
        out.append((at, size, code))
        at += size
        if last & 0x80:
            return out


def clock_table(rom, chain):
    """Returns the offset of the clocks table; it has to lie in the legacy image."""
    legacy, end = chain[0][1], chain[-1][0] + chain[-1][1]
    bit = rom.find(b"\xff\xb8BIT\0", 0, legacy)
    if bit < 0:
        raise RomError("no BIT header")
    head, size, count = _u8(rom, bit + 8), _u8(rom, bit + 9), _u8(rom, bit + 10)
    if size != 6:
        raise RomError(f"BIT tokens of {size} bytes are not known on Turing")
    for i in range(count):
        token = bit + head + i * size
        if _u16(rom, token) == 0x0243:  # id 'C', version 2
            length, payload = _u16(rom, token + 2), _u16(rom, token + 4)
            if length < 24 or payload + length > end:
                raise RomError("BIT token C version 2 is too short or cut off")
            table = _u32(rom, payload + 8)
            if table + len(HEADER) + 10 * ROW > legacy or not rom.startswith(HEADER, table):
                raise RomError("the clocks table has another layout than the known Turing one")
            return table
    raise RomError("no BIT token C version 2")


def ranges(rom):
    table = clock_table(rom, images(rom))
    return {n: struct.unpack_from("<hh", rom, table + len(HEADER) + r * ROW + 3) for n, r in ROWS.items()}


def widen(rom, new):
    """Returns the first image chain with new ranges and a valid legacy checksum."""
    chain = images(rom)
    start, legacy, code = chain[0]
    if start or code:
        raise RomError("the file does not start with a legacy image")
    if sum(rom[:legacy]) & 0xFF:
        raise RomError("the checksum of the legacy image is already wrong")
    end = chain[-1][0] + chain[-1][1]
    if end > GSP_LIMIT:
        raise RomError(f"the images take {end} bytes, GSP-RM accepts {GSP_LIMIT}")
    table = clock_table(rom, chain)
    out = bytearray(rom[:end])
    for name, (low, high) in new.items():
        if not -32768 <= low <= 0 <= high <= 32767:
            raise RomError(f"{name}: the range has to include 0 and fit 16 bits")
        struct.pack_into("<hh", out, table + len(HEADER) + ROWS[name] * ROW + 3, low, high)
    out[legacy - 1] = (out[legacy - 1] - sum(out[:legacy])) & 0xFF
    return bytes(out)


def main(argv=None):
    p = argparse.ArgumentParser(
        description=__doc__.split("\n")[0], epilog="Do not flash the output to a card."
    )
    p.add_argument("rom", type=Path)
    p.add_argument("out", type=Path, nargs="?")
    for name in ROWS:
        p.add_argument(f"--{name}", type=int, nargs=2, metavar=("MIN", "MAX"), help="new range, table MHz")
    a = p.parse_args(argv)
    new = {n: tuple(getattr(a, n)) for n in ROWS if getattr(a, n)}
    if bool(new) != bool(a.out):
        p.error("an output file and at least one new range go together")
    try:
        rom = a.rom.read_bytes()
        for name, (low, high) in ranges(rom).items():
            print(f"{name}: {low}..{high} MHz")
        if new:
            out = widen(rom, new)
            with a.out.open("xb") as f:
                f.write(out)
            changed = [i for i, b in enumerate(out) if b != rom[i]]
            print(f"wrote {len(out)} bytes, changed: " + " ".join(f"{i:#x}" for i in changed))
    except (RomError, OSError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
