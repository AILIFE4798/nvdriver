#!/usr/bin/env python3
"""Original InfoROM locate (`_nv037083rm`, VBIOS ISBN/RI path) in isolated RAM.

Runs the 580.178.04 instructions of `_nv037083rm` with the real InfoROM HAL stub
`_nv037079rm` (chips 0x18-0x23), the real Pmgr offset translation `_nv051772rm`
and the real PROM accessors `_nv054392rm`/`_nv054393rm`/`_nv054394rm` over
synthetic image chains. BAR0 reads are served from a synthetic default-view PROM
window and from a chosen `0xe208` value; nothing else is emulated.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _pf_rom_xform_elf import (
    DIGEST,
    ROOT,
    discover_rm_object,
    link_rom_functions,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_json,
    write_or_check_text,
)

TEXT = 0x10000000
DATA = 0x30000000
STACK = 0x40000000
RODATA = 0x50000000
STOP = 0x60000000
STUBS = 0x70000000
NAMES = [
    "_nv037083rm",
    "_nv037079rm",
    "_nv051772rm",
    "_nv054392rm",
    "_nv054393rm",
    "_nv054394rm",
]
# Synthetic default-view PROM window (same construction in inforom_locate.rs tests).
WINDOW = 0x60000
SENTINEL = 0xA5A5A5A5
NODES = 4
# Case flags (same meaning in the Rust tests).
PMGR = 1  # gpu+0x22e8 non-NULL
VBIOS_PATH = 2  # gpu+0x898() true
SPI_FLAG = 4  # inforom+0x670 set
SPI_DEVICE = 8  # Spi+0x200 returns a device
LOST = 0x10  # gpu+0x917 set (the Pmgr translation refuses, 0x10)
ALL = PMGR | VBIOS_PATH | SPI_FLAG | SPI_DEVICE

GPU = DATA
INFOROM = DATA + 0x10000
PMGR_OBJ = DATA + 0x14000
SPI = DATA + 0x18000
VBIOS = DATA + 0x1C000
NODE = DATA + 0x20000
OUT = DATA + 0x30000
DEVICE = 0x00DE_71CE_0000_0001


def window(spec: list[int]) -> bytearray:
    data = bytearray((i * 7 + 19) & 0xFF for i in range(WINDOW))
    for n in range(spec[2]):
        rel, ext, _code, magic, kind, delta, size = spec[3 + 7 * n : 10 + 7 * n]
        if magic == 0:
            continue
        rec = (rel + ext) & 0xFFFFFFFF
        struct.pack_into("<I", data, rec, magic)
        struct.pack_into("<I", data, rec + 4, delta)
        struct.pack_into("<H", data, rec + 10, kind)
        struct.pack_into("<I", data, (rec + delta + 10) & 0xFFFFFFFF, size)
    return data


def node(rel, ext, code, magic=0x4E425349, kind=0x4952, delta=0xE, size=0xB010):
    return [rel, ext, code, magic, kind, delta, size]


BV = 0x5642
RI = 0x4952


def specs() -> list[list[int]]:
    cases: list[tuple[int, int, list[list[int]]]] = []
    # Observed layouts (record offsets only; no ROM bytes).
    # Tesla V100 SXM2 b3, stock trace: BV image at 0x3e800 (ext 0x38), RI at 0x3f800 (ext 0xde2).
    v100 = [node(0x3E800, 0x38, 0x70, kind=BV), node(0x3F800, 0xDE2, 0x70, delta=0xE, size=0xB010)]
    # Tesla P40, greg-a-atkinson #1468: BV record at 0x38038, RI at 0x395e0 (u32(rec+4)=0x10).
    p40 = [node(0x38000, 0x38, 0x70, kind=BV), node(0x39000, 0x5E0, 0x70, delta=0x10, size=0x8010)]
    # Maxwell nvflash corpus (image-relative): RI record at 0x299e2, area 0x5000, NVGI prefix 0x600.
    gm107 = [node(0x28A00, 0x38, 0x70, kind=BV), node(0x29000, 0x9E2, 0x70, delta=0xE, size=0x5010)]
    for e208 in (0xA01, 0xA00, 0x0, 0x1, 0x601, 0x801, 0x800, 0xA02, 0xFFFFFFFF, 0x1000A01, 0x201, 0xE01):
        cases.append((e208, ALL, v100))
        cases.append((e208, ALL, p40))
        cases.append((e208, ALL, gm107))
    # The record ahead of the 0x70 images is not consulted; non-0x70 nodes are skipped.
    lead = [node(0, 0x1C0, 0), node(0x10000, 0x38, 3, magic=0)]
    cases.append((0xA01, ALL, lead + v100))
    cases.append((0xA01, ALL, lead + p40))
    # Gates: each with the P40 layout.
    for flags in (0, PMGR, PMGR | VBIOS_PATH, PMGR | VBIOS_PATH | SPI_FLAG, ALL & ~SPI_FLAG,
                  ALL & ~VBIOS_PATH, ALL & ~PMGR, ALL | LOST):
        cases.append((0xA01, flags, p40))
    # Absent: no node, only BV, no 0x70 image, record checks byte by byte.
    cases.append((0xA01, ALL, []))
    cases.append((0xA01, ALL, [node(0x38000, 0x38, 0x70, kind=BV)]))
    cases.append((0xA01, ALL, [node(0x39000, 0x5E0, 0xE0, delta=0x10, size=0x8010)]))
    for magic in (0, 0x4E425348, 0x4E425249, 0x4E435349, 0x4F425349):
        cases.append((0xA01, ALL, [node(0x39000, 0x5E0, 0x70, magic=magic, delta=0x10, size=0x8010)]))
    for kind in (0x4953, 0x4A52, 0x4949, 0x5252, 0x6972):
        cases.append((0xA01, ALL, [node(0x39000, 0x5E0, 0x70, kind=kind, delta=0x10, size=0x8010)]))
    # The first RI record wins; a later one is not read.
    cases.append((0xA01, ALL, [node(0x20000, 0x40, 0x70, delta=0x10, size=0x2010)] + p40))
    # A rejected RI-typed record before the right one: wrong second byte.
    cases.append((0xA01, ALL, [node(0x20000, 0x40, 0x70, kind=0x4A52)] + p40))
    # Arithmetic: small, zero and wrapping sizes; record offsets that are not dword aligned.
    for delta, size in ((0, 0x10), (0x10, 0), (0x10, 0xF), (0x13, 0x1010), (0x1, 0xFFFFFFFF), (0x7FF, 0x40010)):
        cases.append((0xA01, ALL, [node(0x39000, 0x5E0, 0x70, delta=delta, size=size)]))
    for ext in (0x5E1, 0x5E2, 0x5E3):
        cases.append((0xA01, ALL, [node(0x39000, ext, 0x70, delta=0xE, size=0x8010)]))
    rows = []
    for e208, flags, nodes in cases:
        require(len(nodes) <= NODES, "too many nodes")
        flat = [e208, flags, len(nodes)]
        for n in nodes + [[0] * 7] * (NODES - len(nodes)):
            flat += n
        rows.append(flat)
    return rows


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--check", action="store_true", help="Verify vectors and report without writing.")
    p.add_argument("--rm-object", default=None, help="Path to 580.178.04 nv-kernel.o_binary.")
    return p


def main(argv: list[str] | None = None) -> int:
    options = build_parser().parse_args(argv)
    unicorn, x86 = require_unicorn()
    parsed = parse_elf64_rm_object(discover_rm_object(options.rm_object))
    syms = parsed["defined"]
    text, rodata = link_rom_functions(
        parsed, NAMES, text_base=TEXT, rodata_base=RODATA, thunk_rax_addr=STOP + 0x100
    )
    uc = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    uc.mem_map(TEXT, (len(text) + 4095) & ~4095)
    uc.mem_write(TEXT, bytes(text))
    uc.mem_map(RODATA, (len(rodata) + 4095) & ~4095)
    uc.mem_write(RODATA, rodata)
    uc.mem_map(DATA, 0x40000)
    uc.mem_map(STACK, 0x10000)
    uc.mem_map(STOP, 4096)
    uc.mem_map(STUBS, 4096)

    def address(n: str) -> int:
        return TEXT + syms[n]["st_value"]

    # Indirect callees that are not part of the algorithm under test.
    stub_true = STUBS  # mov eax, 1; ret
    stub_false = STUBS + 0x10  # xor eax, eax; ret
    stub_device = STUBS + 0x20  # movabs rax, DEVICE; ret
    stub_null = STUBS + 0x30  # xor eax, eax; ret
    uc.mem_write(stub_true, b"\xb8\x01\x00\x00\x00\xc3")
    uc.mem_write(stub_false, b"\x31\xc0\xc3")
    uc.mem_write(stub_device, b"\x48\xb8" + struct.pack("<Q", DEVICE) + b"\xc3")
    uc.mem_write(stub_null, b"\x31\xc0\xc3")

    def w8(a: int, v: int) -> None:
        uc.mem_write(a, bytes([v]))

    def w32(a: int, v: int) -> None:
        uc.mem_write(a, struct.pack("<I", v & 0xFFFFFFFF))

    def w64(a: int, v: int) -> None:
        uc.mem_write(a, struct.pack("<Q", v))

    def ret(value: int) -> None:
        rsp = uc.reg_read(x86.UC_X86_REG_RSP)
        rip = struct.unpack("<Q", uc.mem_read(rsp, 8))[0]
        uc.reg_write(x86.UC_X86_REG_RAX, value)
        uc.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        uc.reg_write(x86.UC_X86_REG_RIP, rip)

    state: dict = {}
    addr_reg = address("_nv053907rm")
    addr_logs = (address("_nv047867rm"), address("_nv047869rm"), address("_nv046745rm"))

    def hook(emu, pc, _size, _user):
        if pc == STOP + 0x100:
            emu.reg_write(x86.UC_X86_REG_RIP, emu.reg_read(x86.UC_X86_REG_RAX))
        elif pc == addr_reg:
            require(emu.reg_read(x86.UC_X86_REG_RDI) == GPU + 0x4120, "register read on another object")
            reg = emu.reg_read(x86.UC_X86_REG_RCX) & 0xFFFFFFFF
            state["reads"].append(reg)
            if reg == 0xE208:
                ret(state["e208"])
            else:
                offset = reg - 0x300000
                require(0 <= offset and offset + 4 <= WINDOW and offset & 3 == 0, f"read {reg:#x}")
                ret(struct.unpack_from("<I", state["window"], offset)[0])
        elif pc in addr_logs:
            ret(0)

    uc.hook_add(unicorn.UC_HOOK_CODE, hook)

    rows = []
    for spec in specs():
        e208, flags, count = spec[:3]
        state["reads"] = []
        state["e208"] = e208
        state["window"] = window(spec)
        uc.mem_write(DATA, bytes(0x40000))
        # OBJGPU: Pmgr, gpu+0x898, OBJVBIOS, Spi, Pmu (NULL), lost flags.
        w64(GPU + 0x22E8, PMGR_OBJ if flags & PMGR else 0)
        w64(GPU + 0x898, stub_true if flags & VBIOS_PATH else stub_false)
        w64(GPU + 0x20C8, VBIOS)
        w64(GPU + 0x20F0, SPI)
        w64(GPU + 0x2120, 0)
        w8(GPU + 0x917, 1 if flags & LOST else 0)
        w64(INFOROM + 0x3A8, address("_nv037079rm"))
        w8(INFOROM + 0x670, 1 if flags & SPI_FLAG else 0)
        w64(PMGR_OBJ + 0x220, address("_nv051772rm"))
        w64(SPI + 0x198, stub_true)
        w64(SPI + 0x200, stub_device if flags & SPI_DEVICE else stub_null)
        head = 0
        for n in reversed(range(count)):
            rel, ext, code = spec[3 + 7 * n : 6 + 7 * n]
            at = NODE + n * 0x20
            w32(at, rel)
            w32(at + 4, 0)
            w32(at + 8, ext)
            w8(at + 0xC, code)
            w64(at + 0x10, head)
            head = at
        w64(VBIOS + 0xFD0, head)
        w64(OUT, SENTINEL | (SENTINEL << 32))
        for k in (8, 12, 16, 20):
            w32(OUT + k, SENTINEL)
        uc.reg_write(x86.UC_X86_REG_RDI, GPU)
        uc.reg_write(x86.UC_X86_REG_RSI, INFOROM)
        uc.reg_write(x86.UC_X86_REG_RDX, OUT)  # device
        uc.reg_write(x86.UC_X86_REG_RCX, OUT + 8)  # type
        uc.reg_write(x86.UC_X86_REG_R8, OUT + 12)  # offset
        uc.reg_write(x86.UC_X86_REG_R9, OUT + 16)  # size
        uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFE8)
        uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        w64(STACK + 0xFFE8, STOP)
        uc.emu_start(address("_nv037083rm"), STOP, count=200000)
        require(uc.reg_read(x86.UC_X86_REG_RIP) == STOP, f"_nv037083rm did not return for {spec}")
        status = uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF
        device = struct.unpack("<Q", uc.mem_read(OUT, 8))[0]
        kind, offset, size = struct.unpack("<III", uc.mem_read(OUT + 8, 12))
        digest = 0xCBF29CE484222325
        for reg in state["reads"]:
            for b in struct.pack("<I", reg):
                digest = ((digest ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
        rows.append(
            {
                "spec": spec,
                "status": status,
                "offset": offset,
                "size": size,
                "device_written": device == DEVICE,
                "type": kind,
                "reads": len(state["reads"]),
                "read_digest": digest,
            }
        )

    lines = [
        "// Generated by tools/generate_inforom_locate_oracle.py; do not edit.",
        "// Original _nv037083rm (VBIOS ISBN/RI path), _nv051772rm and _nv054392rm on synthetic chains.",
        f"// spec: [0xe208, flags, nodes, ([rel, ext, code, magic, kind, delta, size] x {NODES})];",
        f"// untouched outputs read {SENTINEL:#x}; reads count and FNV-1a-64 every BAR0 dword address.",
        "const LOCATE_CASES: &[LocateCase] = &[",
    ]
    for r in rows:
        lines.append(
            f"    LocateCase {{ spec: {r['spec']}, status: {r['status']:#x}, offset: {r['offset']:#x}, "
            f"size: {r['size']:#x}, device: {str(r['device_written']).lower()}, kind: {r['type']:#x}, "
            f"reads: {r['reads']}, digest: {r['read_digest']:#x} }},"
        )
    lines.append("];")
    write_or_check_text(
        ROOT / "src/nvidia/src/gpu/inforom_locate_vectors.rs",
        "\n".join(lines) + "\n",
        options.check,
        "InfoROM locate Rust vectors",
    )
    report = {
        "artifact_sha256": DIGEST,
        "functions": NAMES,
        "cases": len(rows),
        "interceptions": [
            "_nv053907rm: BAR0 0x300000+x from a synthetic default-view window, 0xe208 from the case",
            "indirect thunk forwarding; gpu+0x898, Spi+0x198 and Spi+0x200 are constant stubs",
            "log/assert diagnostics return 0",
        ],
        "limits": [
            "No hardware access and no register write is reachable on this path",
            "The HAL path (ir+0x3a8 success, Turing+ _nv037080rm) is not exercised",
            "Pmu (gpu+0x2120) is NULL; its gate is on the HAL path only",
        ],
        "rows": rows,
    }
    write_or_check_json(
        ROOT / "reports/inforom-locate-oracle.json", report, options.check, "InfoROM locate JSON report"
    )
    print(len(rows), "original InfoROM locate cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
