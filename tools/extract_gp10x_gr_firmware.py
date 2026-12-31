#!/usr/bin/env python3
"""Write the GP102 / GP104 / GP106 graphics firmware files from the user's NVIDIA 580.178.04 driver.

The Pascal graphics bring-up in PR #332 requests twelve files per chip; nothing on master reads them yet: nvidia/<chip>/gr/{fecs,gpccs}_{bl,inst,data,sig}.bin
and the four sw_*.bin tables. The linux-firmware copies date from 2016/17. On the P106-100 this was
tested on, the old FECS code reports error 0x18 from a check of registers 0x21e58 and 0x21e5c and the
card does not run CUDA. The stock 580.178.04 driver selects newer records for the same cards. This tool decodes exactly those
records from the user's own kernel object and writes them in the container formats the loader reads.

Selected records (addresses of the project's analysis database, see tools/extract_gv100_firmware.py):
  netlist      GP102 0x11482d0, GP106 0x11482e8, GP104 0x11484f8 (regions 0..7 give inst, data and sw_*)
  signatures   FECS and GPCCS, one pair per chip
  bootloaders  FECS 0x11492f0 with descriptor 0x11493f8, GPCCS 0x114a478 with descriptor 0x114a568 (all chips)

Only addresses, sizes and SHA-256 digests are kept in this file. Every decoded record is checked against
its digest before anything is written. No CPU code from the object is used and the output is not
authenticated here: the GPU's secure boot is the authority.

Output layout (little endian):
  <out>/nvidia/<chip>/gr/fecs_inst.bin, fecs_data.bin, gpccs_inst.bin, gpccs_data.bin
      netlist regions 1, 0, 3 and 2, raw falcon code and data
  <out>/nvidia/<chip>/gr/fecs_sig.bin, gpccs_sig.bin
      the 192 byte LSF signature record, unchanged
  <out>/nvidia/<chip>/gr/fecs_bl.bin, gpccs_bl.bin  (576 bytes)
      0   u32 magic 0x3b1d14f0, version 1, size 0, header offset 32, data offset 64, data size 512
      32  the 24 byte bootloader descriptor record (six u32)
      64  the 512 byte bootloader record (code 256, data 256)
  <out>/nvidia/<chip>/gr/sw_bundle_init.bin, sw_ctx.bin, sw_nonctx.bin, sw_method_init.bin
      netlist regions 4, 5, 6 and 7, rows of {addr, data} (sw_ctx: {addr, 0, data})

Install the result under /lib/firmware/updates (searched before /lib/firmware). Nouveau loads the same
file names and then gets these files too, which is untested: remove them before going back to nouveau.
  sudo mkdir -p /lib/firmware/updates
  sudo cp -r <out>/nvidia /lib/firmware/updates/
"""
import argparse
import hashlib
from pathlib import Path
import struct
import sys
import zlib

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary  # noqa: E402
from _elf64_reader import Elf64Relocatable  # noqa: E402
from extract_gv100_firmware import _atomic_write_bytes  # noqa: E402

RODATA_BASE = 0x0111D660
DEFAULT_OUT = ROOT / "target/firmware/gp10x-gr"

# Descriptor addresses selected by the original driver, chip by chip. GP102 is read from the original's
# own selection (netlist slot, then the FECS and GPCCS signature getters); no GP102 card has run it here.
CHIPS = {
    "gp102": {"netlist": 0x11482D0, "fecs_sig": 0x1148AE0, "gpccs_sig": 0x1149C98},
    "gp104": {"netlist": 0x11484F8, "fecs_sig": 0x1148CC0, "gpccs_sig": 0x1149E60},
    "gp106": {"netlist": 0x11482E8, "fecs_sig": 0x1148AF8, "gpccs_sig": 0x1149CB0},
}
# Bootloader code record and its 24 byte descriptor record, the same for all three chips.
BOOTLOADERS = {"fecs": (0x11492F0, 0x11493F8), "gpccs": (0x114A478, 0x114A568)}
FALCON_ID = {"fecs": 2, "gpccs": 3}
NETLIST_REGIONS = {
    0: "fecs_data", 1: "fecs_inst", 2: "gpccs_data", 3: "gpccs_inst",
    4: "sw_bundle_init", 5: "sw_ctx", 6: "sw_nonctx", 7: "sw_method_init",
}
ROW_BYTES = {"sw_bundle_init": 8, "sw_ctx": 12, "sw_nonctx": 8, "sw_method_init": 8}
MAX_ROWS = 4096  # the loader (kernel/gp107_gr.rs) accepts 1..=4096 complete rows
BL_MAGIC = 0x3B1D14F0
BL_HEADER_BYTES = 64
BL_PAYLOAD_BYTES = 512
SIGNATURE_BYTES = 192

# SHA-256 of each decoded record. The netlist, signature and bootloader digests were taken from the
# emulated and the static selection of the original driver and from this tool's own decode; all agree.
RECORD_SHA256 = {
    0x11482D0: "0cdb9b0c351dd24a2ab4d0c493384d37151375b6cf649e2743ec193a6807f436",
    0x11482E8: "974467b6d8f2b58299d9e4eb53f86080b03710216ad37e9b34eb0675f93a303e",
    0x11484F8: "0cfca0632f33f37d92261e2e833cf311d12a5264458148780dba2c6c1c9d27da",
    0x1148AE0: "b344315ce4f60ab5541349b222df47d5235a95795f6f92a163a9fa6e814b0d37",
    0x1149C98: "76a023f9dc2a69895a3878b3f2d3f29767d97720803ff3280400e5a61a76065a",
    0x1148CC0: "bdb7d23cd0d85354377eb65d7343549e83df23c71beb0b0bdcfb77082bfe9a16",
    0x1149E60: "452d32671ff1b40e68e1600db23875b11335c55fda7808e4d77f8f70eda5d356",
    0x1148AF8: "614f03c6d185ed68b7f106390c08ff17cc84ddc805e56e076194584152ddfaa4",
    0x1149CB0: "e6883e3cf46b92124e766ae5a2867660ba2a76619a58682a9af22cf9489df4a3",
    0x11492F0: "a350776acb6d80ac30594f962aa6e02f9ae8080960773914648aeae7aadc504c",
    0x11493F8: "b84cbd2a302f66b68073378c9a9989ef22b4e0e6771263c2b5478d1072b9a011",
    0x114A478: "7f78dd896c0efef9eac0c2db7e7f9f10682394b5a16478a306ab7188aeea9e39",
    0x114A568: "8dfd044c4ebd59782df05899d29447161e388adfa935e1d1bfe5b516b14d23ae",
}
# SHA-256 of each written file, so that a change to the container writer is noticed too. The GP104 and
# GP106 digests are those of the files that ran CUDA on a GTX 1070 and a P106-100; the GP102 digests come
# from this tool alone.
OUTPUT_SHA256 = {
    "gp102": {
        "fecs_bl": "28570e916907c18a454916b2b22c539d162d60dfdd700660b571782189442807",
        "fecs_data": "013d5585a58fab3dcdfaee7a12891239b9a259604926ad25f60690c6a73741cc",
        "fecs_inst": "7076305d0491cc3f60334c020c81022ea28751b9e06f049a4b8bb50f1e55000b",
        "fecs_sig": "b344315ce4f60ab5541349b222df47d5235a95795f6f92a163a9fa6e814b0d37",
        "gpccs_bl": "302d719d56b68b5641d659b05a84dde870072c31ecf931491f5303ebce1d62c5",
        "gpccs_data": "017efa2298ead46ada9a0b696020b7e7de023c22a693de7356e246b2d7a934d1",
        "gpccs_inst": "4b2625b95d503e92b12c2a330650c8179786c65e57e8872246a09ccf6995f6f8",
        "gpccs_sig": "76a023f9dc2a69895a3878b3f2d3f29767d97720803ff3280400e5a61a76065a",
        "sw_bundle_init": "5f543872e72731f164e9e9f1fc19fc30e73a508629d2c6d0724fe6247c976c50",
        "sw_ctx": "4fbf1359bf01f626be49060da106bb6b924e1bead03ad5ffe778db30927d9e0c",
        "sw_method_init": "1123176ec93df9046b3fb5071141235424c101e405294f505494e00ba925a719",
        "sw_nonctx": "b86dd5b2af157793d371a60b0fbb2c180871f4998dd5c81cb2cd8a821e4db712",
    },
    "gp104": {
        "fecs_bl": "28570e916907c18a454916b2b22c539d162d60dfdd700660b571782189442807",
        "fecs_data": "f4e4e076313432675bf8714225f8e6774e0c6e130637861b6c246c5b349eafb0",
        "fecs_inst": "ed651713051505cf4305d73c47daa406c3668e55cb39d143336d03155a44e9e2",
        "fecs_sig": "bdb7d23cd0d85354377eb65d7343549e83df23c71beb0b0bdcfb77082bfe9a16",
        "gpccs_bl": "302d719d56b68b5641d659b05a84dde870072c31ecf931491f5303ebce1d62c5",
        "gpccs_data": "d5bf0a085ff3e1870787f8ed8a8b5326cbbddd6f02dcb715811f1e28017732d5",
        "gpccs_inst": "6fc93ad33e08856233cca6fbdd423ed507395a38cc4fbd8d5bd68d16731d0444",
        "gpccs_sig": "452d32671ff1b40e68e1600db23875b11335c55fda7808e4d77f8f70eda5d356",
        "sw_bundle_init": "5f543872e72731f164e9e9f1fc19fc30e73a508629d2c6d0724fe6247c976c50",
        "sw_ctx": "4fbf1359bf01f626be49060da106bb6b924e1bead03ad5ffe778db30927d9e0c",
        "sw_method_init": "1123176ec93df9046b3fb5071141235424c101e405294f505494e00ba925a719",
        "sw_nonctx": "b86dd5b2af157793d371a60b0fbb2c180871f4998dd5c81cb2cd8a821e4db712",
    },
    "gp106": {
        "fecs_bl": "28570e916907c18a454916b2b22c539d162d60dfdd700660b571782189442807",
        "fecs_data": "d58be8465ea8c0cd6254257b5aed7b2742452ffc20c20dddd9387928a9e10363",
        "fecs_inst": "d39fee7b4c8626bfbca8db0f42aa24ad0a0015a4c9220c7a069a9f7098f955f0",
        "fecs_sig": "614f03c6d185ed68b7f106390c08ff17cc84ddc805e56e076194584152ddfaa4",
        "gpccs_bl": "302d719d56b68b5641d659b05a84dde870072c31ecf931491f5303ebce1d62c5",
        "gpccs_data": "5b697f9fe65b80819a089e0141d0d1858a0c7895f9530d02b4a86a56f2184721",
        "gpccs_inst": "0b71df9585b27ddeb4db9206e8a0cc52815938b4b267d116dfd5d2f3572e9b75",
        "gpccs_sig": "e6883e3cf46b92124e766ae5a2867660ba2a76619a58682a9af22cf9489df4a3",
        "sw_bundle_init": "5f543872e72731f164e9e9f1fc19fc30e73a508629d2c6d0724fe6247c976c50",
        "sw_ctx": "4fbf1359bf01f626be49060da106bb6b924e1bead03ad5ffe778db30927d9e0c",
        "sw_method_init": "1123176ec93df9046b3fb5071141235424c101e405294f505494e00ba925a719",
        "sw_nonctx": "b86dd5b2af157793d371a60b0fbb2c180871f4998dd5c81cb2cd8a821e4db712",
    },
}


class ExtractError(Exception):
    """The object does not hold what this tool expects."""


class Rodata:
    """The `.rodata` section of the kernel object, with descriptor decoding by canonical address."""

    def __init__(self, raw: bytes):
        # The caller passes the bytes it checked against the reference digest. Reading the file again here
        # could parse an object that was never checked.
        elf = Elf64Relocatable(raw)
        self._index = elf.section_index(".rodata")
        self._data = elf.section_data(self._index)
        self._symbols = elf.symbols()
        self._relocations = {
            offset: (symbol, addend)
            for offset, symbol, _kind, addend in elf.relocations(".rela.rodata")
        }

    def _offset(self, address: int, length: int) -> int:
        offset = address - RODATA_BASE
        if offset < 0 or offset + length > len(self._data):
            raise ExtractError(f"{address:#x}+{length:#x} is outside .rodata")
        return offset

    def _pointer(self, address: int) -> int:
        entry = self._relocations.get(self._offset(address, 8))
        if entry is None:
            raise ExtractError(f"no relocation at {address:#x}")
        symbol = self._symbols[entry[0]]
        if symbol["st_shndx"] != self._index:
            raise ExtractError(f"{address:#x} does not point into .rodata")
        return RODATA_BASE + symbol["st_value"] + entry[1]

    def record(self, address: int) -> bytes:
        """Decode the descriptor at `address`: u32 decoded size, u32 stored bytes, u64 pointer, u32 flags."""
        offset = self._offset(address, 24)
        size, stored, _pointer, flags = struct.unpack_from("<IIQI", self._data, offset)
        start = self._offset(self._pointer(address + 8), stored)
        packed = self._data[start:start + stored]
        if not flags & 1:
            decoded = packed
        else:
            inflater = zlib.decompressobj(-15)
            decoded = inflater.decompress(packed, size + 1)
            if not inflater.eof:
                raise ExtractError(f"descriptor {address:#x} does not end inside its stored bytes")
        if len(decoded) != size:
            raise ExtractError(f"descriptor {address:#x} decodes to {len(decoded)} bytes, not {size}")
        expected = RECORD_SHA256.get(address)
        if expected is not None and hashlib.sha256(decoded).hexdigest() != expected:
            raise ExtractError(f"descriptor {address:#x}: decoded record does not match its pinned digest")
        return decoded


def netlist_regions(netlist: bytes) -> dict:
    """Return {region id: bytes} for regions 0..7. The netlist is {u32, u32 count, count * (id, size, start)}."""
    count, = struct.unpack_from("<I", netlist, 4)
    found = {}
    for index in range(count):
        region, size, start = struct.unpack_from("<III", netlist, 8 + 12 * index)
        if start + size > len(netlist):
            raise ExtractError(f"netlist region {region} lies outside the netlist")
        if region in NETLIST_REGIONS:
            if region in found:
                raise ExtractError(f"netlist holds region {region} twice")
            found[region] = netlist[start:start + size]
    if sorted(found) != sorted(NETLIST_REGIONS):
        raise ExtractError("netlist lacks one of regions 0..7")
    return found


def bootloader_file(descriptor: bytes, payload: bytes) -> bytes:
    """Header and descriptor in front of the 512 byte record, as the loader's `graphics()` reads them."""
    if len(descriptor) != 24 or len(payload) != BL_PAYLOAD_BYTES:
        raise ExtractError("bootloader record or descriptor has an unexpected size")
    header = struct.pack("<6I", BL_MAGIC, 1, 0, 32, BL_HEADER_BYTES, len(payload))
    return header + bytes(8) + descriptor + bytes(8) + payload


def check_signature(name: str, signature: bytes) -> None:
    """The loader's `Signature::parse` and `signed_for`: 192 bytes, depmap count <= 11, own falcon, versioned."""
    if len(signature) == SIGNATURE_BYTES:
        falcon, versioning, _version, depmap = struct.unpack_from("<4I", signature, 72)
    if (len(signature) != SIGNATURE_BYTES or depmap > 11 or falcon != FALCON_ID[name] or versioning == 0):
        raise ExtractError(f"{name} signature record is not a versioned {name} signature")


def check_table(name: str, table: bytes) -> None:
    rows, rest = divmod(len(table), ROW_BYTES[name])
    if rest or not 1 <= rows <= MAX_ROWS:
        raise ExtractError(f"{name} holds {len(table)} bytes, not 1..{MAX_ROWS} rows of {ROW_BYTES[name]}")


def chip_files(rodata: Rodata, chip: str) -> dict:
    """The twelve files of one chip: {file name without '.bin': bytes}."""
    selected = CHIPS[chip]
    regions = netlist_regions(rodata.record(selected["netlist"]))
    files = {NETLIST_REGIONS[region]: data for region, data in regions.items()}
    for name in ROW_BYTES:
        check_table(name, files[name])
    for name, (code, descriptor) in BOOTLOADERS.items():
        signature = rodata.record(selected[f"{name}_sig"])
        check_signature(name, signature)
        files[f"{name}_sig"] = signature
        files[f"{name}_bl"] = bootloader_file(rodata.record(descriptor), rodata.record(code))
    pinned = OUTPUT_SHA256[chip]
    for name, data in files.items():
        if pinned and hashlib.sha256(data).hexdigest() != pinned[name]:
            raise ExtractError(f"{chip}/gr/{name}.bin does not match its pinned digest")
    return files


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--chip", choices=(*CHIPS, "all"), required=True,
                        help="chip whose graphics firmware to write (gp102 has not been run on a card here)")
    parser.add_argument("--rm-object", type=Path,
                        help="580.178.04 nv-kernel.o_binary (default: NV_RS_580_BINARY, target/, /usr/src)")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT,
                        help=f"output directory; files go to OUT/nvidia/<chip>/gr (default: {DEFAULT_OUT})")
    parser.add_argument("--check", action="store_true",
                        help="write nothing; fail if an existing output file is missing or differs")
    return parser.parse_args(argv)


def main(argv=None) -> int:
    arguments = parse_args(argv)
    # Status 3 identifies a source-object failure rather than an output failure.
    source = (arguments.rm_object or resolve_580_binary()).resolve()
    if not source.is_file():
        print(f"kernel object not found: {source}\n"
              "Pass --rm-object /path/to/580.178.04/nvidia/nv-kernel.o_binary", file=sys.stderr)
        return 3
    if source == arguments.out.resolve() or source.is_relative_to(arguments.out.resolve()):
        raise SystemExit("the output directory must not contain the source object")
    try:
        data = source.read_bytes()
    except OSError as error:
        print(f"cannot read kernel object: {error}", file=sys.stderr)
        return 3
    if hashlib.sha256(data).hexdigest() != REFERENCE_580_SHA256:
        print("the kernel object is not the 580.178.04 build these records were taken from", file=sys.stderr)
        return 3
    try:
        rodata = Rodata(data)
        chips = list(CHIPS) if arguments.chip == "all" else [arguments.chip]
        written = {chip: chip_files(rodata, chip) for chip in chips}
    except ExtractError as error:
        print(f"{source}: {error}", file=sys.stderr)
        return 3
    for chip, files in written.items():
        directory = arguments.out / "nvidia" / chip / "gr"
        for name, content in files.items():
            path = directory / f"{name}.bin"
            if arguments.check:
                if not path.is_file() or path.read_bytes() != content:
                    raise SystemExit(f"stale or missing: {path}")
            else:
                try:
                    _atomic_write_bytes(path, content)
                except OSError as error:
                    print(f"cannot write {path}: {error}", file=sys.stderr)
                    return 1
        print(f"{chip}: {len(files)} files, {sum(map(len, files.values()))} bytes, {directory}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
