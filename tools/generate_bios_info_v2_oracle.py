#!/usr/bin/env python3
"""Run the original 580.178.04 BIOS_GET_INFO_V2 handler `_nv057395rm` under Unicorn.

`0x20800810` (`NV2080_CTRL_CMD_BIOS_GET_INFO_V2`) is exported through `_nv057394rm`, which
jumps through subdevice slot `0x178`; `_nv006046rm` binds `_nv057395rm` there for RM variant 2
(monolithic RM, the pre-GSP chips). The handler reads the GPU object from
`*(*(subdevice + 0x158) + 0xe0)`, OBJVBIOS from GPU+`0x20c8`, and answers each
`{ index, data }` entry of the list.

The tool links `_nv057395rm` with its callees `_nv060100rm` (revision and OEM revision,
OBJVBIOS+`0x3bc`/`0x3c0`) and `_nv021824rm` (two bytes of the GPU+`0x20d0` object), runs it on
a mock GPU whose VBIOS object holds a chosen revision and OEM revision and is otherwise zero,
with GPU+`0x9a0` clear and GPU+`0x98a` set, and answers `_nv060058rm` (the PCIR word of the
ROM image, index 11) with 0. These are the assumptions `nvml_ctrl::bios_info_v2_with_version`
states. Each case is a count and a list of indices; the status and the 15 data words are
written to `src/nvidia/src/rmapi/bios_info_v2_vectors.rs`.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from _fifo_oracle_elf import (  # noqa: E402
    DIGEST,
    ROOT,
    discover_rm_object,
    link_selected_text,
    parse_elf64_rm_object,
    require,
    require_unicorn,
    write_or_check_text,
)

TEXT = 0x10000000
RO = 0x18000000
DATA = 0x30000000
STACK = 0x40000000
FRAME = 0x48000000
STUB = 0x50000000
STOP = 0x60000000

NAME = "_nv057395rm"
LINKED = [NAME, "_nv060100rm", "_nv021824rm"]
PCIR_WORD = "_nv060058rm"
VECTORS = ROOT / "src/nvidia/src/rmapi/bios_info_v2_vectors.rs"

SUBDEVICE = DATA
RESOURCE = DATA + 0x400
GPU = DATA + 0x1000
VBIOS = DATA + 0x8000
BIOS_SUB = DATA + 0xA000
PARAMS = DATA + 0xB000

VERSIONS = ((0x8800_4300, 0x03), (0x8210_0000, 0x7C), (0x8600_3A00, 0x04))


def cases() -> list[tuple[int, list[int]]]:
    out: list[tuple[int, list[int]]] = []
    for count in (0, 16, 17, 0xFFFF_FFFF):
        out.append((count, [0] * 15))
    for index in list(range(14)) + [0x20, 0xFFFF_FFFF]:
        out.append((1, [index]))
    for lst in ([0, 1], [1, 0], [0, 2, 1], [2, 0], [12, 1, 0], [0, 1, 0, 1], [6, 11, 1],
                [5, 0xFFFF_FFFF, 3, 4], list(range(15)), [1] * 15, [0, 1] + [13] * 13):
        out.append((len(lst), lst))
    # A count shorter than the list: entries past the count stay as given.
    out.append((2, [0, 1, 2, 0, 1]))
    return out


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--check", action="store_true", help="Verify the vectors without writing.")
    p.add_argument("--rm-object", default=None, help="Path to 580.178.04 nv-kernel.o_binary.")
    options = p.parse_args(argv)
    unicorn, x86 = require_unicorn()

    parsed = parse_elf64_rm_object(discover_rm_object(options.rm_object))
    defined = parsed["defined"]
    text, ro, external = link_selected_text(
        parsed, LINKED, text_base=TEXT, ro_base=RO, stub_base=STUB
    )
    spans = [(TEXT + defined[n]["st_value"], TEXT + defined[n]["st_value"] + defined[n]["st_size"])
             for n in LINKED]
    pcir = TEXT + defined[PCIR_WORD]["st_value"]

    u = unicorn.Uc(unicorn.UC_ARCH_X86, unicorn.UC_MODE_64)
    for addr, size in ((TEXT, len(text)), (RO, len(ro)), (DATA, 0x10000), (STACK, 0x10000),
                       (FRAME, 0x10000), (STUB, 0x1000), (STOP, 0x1000)):
        u.mem_map(addr, (size + 4095) & ~4095)
    u.mem_write(TEXT, bytes(text))
    u.mem_write(RO, ro)
    state = {"pcir": 0, "other": []}

    def hook(_emu, pc, _size, _user):
        if pc == STOP or any(a <= pc < b for a, b in spans):
            return
        if pc == pcir:
            state["pcir"] += 1
        else:
            state["other"].append(pc)
        rsp = u.reg_read(x86.UC_X86_REG_RSP)
        rip = int.from_bytes(u.mem_read(rsp, 8), "little")
        u.reg_write(x86.UC_X86_REG_RSP, rsp + 8)
        u.reg_write(x86.UC_X86_REG_RAX, 0)
        u.reg_write(x86.UC_X86_REG_RIP, rip)

    u.hook_add(unicorn.UC_HOOK_CODE, hook)

    def run(version: int, oem: int, count: int, indices: list[int]) -> tuple[int, list[int]]:
        u.mem_write(DATA, bytes(0x10000))
        u.mem_write(FRAME, bytes(0x10000))
        u.mem_write(SUBDEVICE + 0x158, struct.pack("<Q", RESOURCE))
        u.mem_write(RESOURCE + 0xE0, struct.pack("<Q", GPU))
        u.mem_write(GPU + 0x20C8, struct.pack("<Q", VBIOS))
        u.mem_write(GPU + 0x20D0, struct.pack("<Q", BIOS_SUB))
        u.mem_write(GPU + 0x98A, b"\x01")
        u.mem_write(VBIOS + 0x3BC, struct.pack("<II", version, oem))
        params = bytearray(124)
        struct.pack_into("<I", params, 0, count)
        for i, index in enumerate(indices[:15]):
            struct.pack_into("<II", params, 4 + 8 * i, index, 0xA5A5_0000 + i)
        u.mem_write(PARAMS, bytes(params))
        u.reg_write(x86.UC_X86_REG_RDI, SUBDEVICE)
        u.reg_write(x86.UC_X86_REG_RSI, PARAMS)
        u.reg_write(x86.UC_X86_REG_RBP, FRAME + 0x8000)
        u.reg_write(x86.UC_X86_REG_RAX, 0xDEADBEEF)
        u.mem_write(STACK + 0xFF00, struct.pack("<Q", STOP))
        u.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFF00)
        u.emu_start(spans[0][0], STOP, count=100000)
        require(u.reg_read(x86.UC_X86_REG_RIP) == STOP, f"{NAME} did not return")
        require(not state["other"], f"unexpected calls {[hex(x) for x in state['other']]}")
        out = bytes(u.mem_read(PARAMS, 124))
        require(struct.unpack_from("<I", out, 0)[0] == count, "count changed")
        for i in range(15):
            index = struct.unpack_from("<I", out, 4 + 8 * i)[0]
            require(index == struct.unpack_from("<I", params, 4 + 8 * i)[0], "index changed")
        data = [struct.unpack_from("<I", out, 8 + 8 * i)[0] for i in range(15)]
        return u.reg_read(x86.UC_X86_REG_RAX) & 0xFFFF_FFFF, data

    rows = []
    for version, oem in VERSIONS:
        for count, indices in cases():
            status, data = run(version, oem, count, indices)
            require(status in (0, 0x1F), f"unexpected status {status:#x}")
            rows.append((version, oem, count, indices, status, data))
    require(state["pcir"] > 0, "index 11 never read the PCIR word")

    def words(values: list[int]) -> str:
        return "[" + ", ".join(f"{v:#x}" for v in values) + "]"

    lines = [
        "// Generated by tools/generate_bios_info_v2_oracle.py; do not edit.",
        f"// Original 580.178.04 `{NAME}` (nv-kernel.o_binary sha256 {DIGEST}) executed under",
        "// Unicorn: (revision, OEM revision, count, indices, status, data words after the call).",
        "// Entry i holds { indices[i], 0xa5a5_0000 + i }; entries past the list are zero.",
        "#[allow(clippy::type_complexity)]",
        "pub(super) const CASES: &[(u32, u8, u32, &[u32], u32, [u32; 15])] = &[",
    ]
    for version, oem, count, indices, status, data in rows:
        lines.append(
            f"    ({version:#x}, {oem:#x}, {count:#x}, &{words(indices[:15])}, {status:#x}, {words(data)}),"
        )
    lines.append("];")
    write_or_check_text(VECTORS, "\n".join(lines) + "\n", options.check, "BIOS_GET_INFO_V2 vectors")
    print(f"{len(rows)} original {NAME} cases ({state['pcir']} PCIR reads answered with 0)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
