#!/usr/bin/env python3
"""Extract packed pre-GSP firmware from the user's NVIDIA 580.178.04 driver.

The original driver carries its signed GPU firmware as packed descriptors in the
kernel object's read-only data. This tool copies the selected descriptors'
stored bytes, unchanged, into one container file that nvidia_rs loads with
request_firmware. It copies data only: no CPU code from the object is used, and
the payloads stay packed exactly as stored.

Container layout, little endian:
  0   magic "NVRSFW01"
  8   u32 version (1), u32 record count
  16  SHA-256 of the source kernel object
  48  records, 64 bytes each:
        u32 descriptor, u32 bundle, u32 tag, u32 decoded_size,
        u32 stored_bytes, u32 flags, u32 offset, u32 reserved,
        SHA-256 of the stored bytes
  ..  stored payload bytes, each 8-byte aligned

`descriptor` and `bundle` are addresses in the project's analysis database and `tag` is
the entry's tag in its tagged bundle; bundle and tag are zero for descriptors
selected directly.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import struct
import sys
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OBJECT_CANDIDATES = (
    Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
    Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
)
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
FETCH_HINT = ("If another driver version is installed, or none: "
              f"`sh {ROOT}/tools/fetch_580_kernel_object.sh` gets the\n"
              "580.178.04 object from NVIDIA's installer. Then pass "
              f"--rm-object {ROOT}/target/stock-580.178.04/nv-kernel.o_binary")
MAGIC = b"NVRSFW01"
# Upper bound enforced by src/nvidia/src/gpu/firmware_pack.rs (Pack::parse).
MAX_RECORDS = 4096
# Tagged bundles selected for GV100 by the recovered ACR and SEC2 getters.
BUNDLES = (0x11430c8, 0x1141ea0, 0x1141350, 0x1141058, 0x1140830, 0x11407a0, 0x11401d8)
# Descriptors selected directly: netlist, LSF signatures and metadata for FECS
# and GPCCS, their bootloaders and the remaining GV100 candidates on record.
DIRECT = (0x1148528, 0x1148cd8, 0x1148e10, 0x1149410, 0x1149e90, 0x114a568, 0x1149308,
          0x114a460, 0x114a478, 0x114c6f8, 0x114cad0, 0x114fb18, 0x11508b0, 0x11509a0,
          0x1150b50, 0x1150c40, 0x1150d30, 0x1150ef8, 0x1150fb8, 0x11510a8, 0x1151528,
          0x1151618, 0x1151b28, 0x1151be8, 0x1151ca8, 0x1151e28, 0x1152368, 0x1152608,
          0x11545e8)
# Images the original loads on a GV100 that the first 59 records lacked
# (reports/gv100-acr-bootstrap-analysis.json). They follow the earlier records
# so those keep their order, descriptors, bundles and tags.
#   0x1146eb0  OBJBSP+0x260: HS image run on NVDEC in MemorySystem Load
#              (tags 0x23 image, 0x18 layout, 0x31/0x32 patch, 0xd/0xe signatures)
#   0x1146be8  OBJBSP+0x270: the bundle the same step uses instead when bits
#              24:20 of register 0x1180fc are at most 6 (_nv044493rm,
#              _nv018167rm); the traced V100 reads 7 and uses 0x1146eb0
#   0x1143718  PMU LS image (0x23) and its descriptor (0x12)
#   0x1140490  SEC2 LS image (0x23), descriptor (0x12) and signature (0x27)
NVDEC_HS_BUNDLES = (0x1146eb0, 0x1146be8)
LATER_BUNDLES = (NVDEC_HS_BUNDLES[0], 0x1143718, 0x1140490, NVDEC_HS_BUNDLES[1])
#   0x1147220  OBJBSP+0x288: NVDEC LS image
# The three records the WPR image builder reads besides the images
# (tools/check_gpu_wpr_blob_binary.py): the Falcon fields +0x490 and +0x4b0 the
# original fills for NVDEC and +0x4b0 for the PMU.
#   0x11471f0  OBJBSP+0x2c8: NVDEC LS image descriptor (364 bytes)
#   0x1147610  OBJBSP+0x2e8: NVDEC LS signature
#   0x114b138  PMU LS signature
LATER_DIRECT = (0x1147220, 0x11471f0, 0x1147610, 0x114b138)
# The header of the boot loader the PMU launcher _nv052043rm uses for the ACR
# unload image (tools/check_gpu_acr_unload_binary.py): tag 0x12 of the bundle
# 0x11432e0 that the PMU function at +370 (_nv052066rm) returns. Its code
# record, tag 0x23, is descriptor 0x114fb18, already selected directly above.
#   0x114fb00  entry and size of the PMU HS boot loader (24 bytes)
UNLOAD_DIRECT = (0x114fb00,)
# GV100 OBJMSENC (NVENC0..2) non-LS Falcon firmware (OBJMSENC+0x218 / +0x230):
#   0x114acd0  _nv046337rm: NVENC ucode image (110,336 B decoded / 59,630 B stored)
#   0x114ae08  _nv046327rm: NVENC segment header (236 B decoded / 79 B stored)
MSENC_DIRECT = (0x114acd0, 0x114ae08)
# GV100 MINION (NVLink 2.0) Falcon firmware bundle (_nv037963rm -> _nv005900rm bit 3):
#   0x114f3e0  tag 0x23: MINION ucode image (8,448 B decoded / 4,306 B stored)
#   0x114f3f8  tag 0x18: MINION 11-word layout header (44 B decoded / 29 B stored)
MINION_BUNDLES = (0x1143968,)

# Maxwell & Pascal pre-GSP firmware bundles recovered via REA from 580.178.04 nv-kernel.o_binary:
#   GM20x (gm20x.fw): _nv016827rm (0x11432b8 ACR HS), _nv016823rm/_nv016824rm (0x1143200/0x1143248 ACR sigs),
#                     _nv052064rm (0x1143330 PMU HS bl), _nv052095rm/_nv052096rm (0x11437b8/0x1143790 PMU LS)
#   GP100 (gp100.fw): _nv016828rm (0x1143290 ACR HS), _nv016825rm (0x11431b8 ACR sigs),
#                     _nv052065rm (0x1143308 PMU HS bl), _nv052097rm (0x1143740 PMU LS)
#   GP10x (gp10x.fw): _nv016888rm (0x1143150 ACR HS + sigs), _nv052065rm (0x1143308 PMU HS bl),
#                     _nv052098rm (0x1143768 PMU LS)
LEGACY_FAMILY_BUNDLES = {
    "gm20x": (0x11432b8, 0x1143200, 0x1143248, 0x1143330, 0x11437b8, 0x1143790),
    "gp100": (0x1143290, 0x11431b8, 0x1143308, 0x1143740),
    "gp10x": (0x1143150, 0x1143308, 0x1143768, 0x11432e0),  # GP104 Devinit PMU loader
    # ACR load, SEC2 boot loader, ACR unload image and signatures, PMU boot loader.
    "gp104-runtime": (0x1143150, 0x11401d8, 0x11413c0, 0x11410e8, 0x11432e0),
}

# GM107 GR netlist: FECS/GPCCS non-secure images and init lists (`_nv032796rm`, HAL 0x18).
GM107_GR_DESCRIPTORS = (0x1147e08,)

# Direct descriptors used by the GP104 protected-region image writer.
GP104_WPR_DESCRIPTORS = (
    0x11484f8,  # Graphics netlist
    0x11492f0, 0x11493f8, 0x1148cc0,  # FECS boot loader, metadata, signature
    0x114a478, 0x114a568, 0x1149e60,  # GPCCS
    0x1147148, 0x1147118, 0x1147160, 0x1147130, 0x11475e0,  # Both NVDEC images and shared signature
    0x114f698, 0x114f680, 0x114b120,  # PMU image, layout, signature
    0x1153af0, 0x1153b08, 0x1153b20,  # SEC2
)
# GP104 OBJMSENC (NVENC0..1) non-LS Falcon firmware (OBJMSENC+0x218 / +0x230):
#   0x114aca0  _nv046336rm: NVENC ucode image (110,336 B decoded / 59,606 B stored)
#   0x114add8  _nv046326rm: NVENC segment header (236 B decoded / 79 B stored)
GP104_NVENC_DESCRIPTORS = (0x114aca0, 0x114add8)
# Direct descriptors for the GP100 protected-region image. The addresses are GP100_WPR_DIRECT of the
# P100 diagnostic patch published with PR #382
# (docs/pascal-validation-2026-12-03/p100-runtime-diagnostic.patch). The roles follow the order of the
# GP104 list above. The PMU LS bundle 0x1143740 has the PMU image and layout but not its signature.
# The image writer in src/nvidia/src/gpu/wpr_blob.rs leaves the NVDEC and SEC2 records unread.
GP100_WPR_DESCRIPTORS = (
    0x1147e20,  # Graphics netlist
    0x11492f0, 0x11493f8, 0x11486c0,  # FECS boot loader, metadata, signature
    0x114a478, 0x114a568, 0x1149878,  # GPCCS
    0x1147100, 0x11470d0, 0x11475c8,  # NVDEC image, layout, signature
    0x114f6c8, 0x114f6b0, 0x114b108,  # PMU image, layout, signature
    0x1153898, 0x11538b0, 0x11538f8,  # SEC2
)
FAMILY_DESCRIPTORS = {
    "gm20x": GM107_GR_DESCRIPTORS,
    "gp100": GP100_WPR_DESCRIPTORS,
    "gp104-runtime": GP104_WPR_DESCRIPTORS + GP104_NVENC_DESCRIPTORS,
}
# Bundle-carried descriptors looked up directly by Pack::descriptor() on GV100
# (wpr_blob.rs / pmu_level.rs for PMU+SEC2 LS, pmu_bringup.rs for MINION).
GV100_BUNDLE_DIRECT = (
    0x114f6e0, 0x114f6f8,  # PMU LS (bundle 0x1143718)
    0x1153b38, 0x1153b50, 0x1153b68,  # SEC2 LS (bundle 0x1140490)
    0x114f3e0, 0x114f3f8,  # MINION (bundle 0x1143968)
)
# Required (bundle, tag) pairs checked by runtime bring-up
# (run_legacy_acr_hs_falcon, gp106_acr::records_present / prepare_loader, acr_load,
# acr_unload::records_present, gp104_pmu_i2c, wpr_blob, nvlink_gv100, and nvdec_hs_run::prepare_tagged).
FAMILY_REQUIRED_TAGS = {
    "gv100": (
        (0x11430c8, 0x26), (0x11430c8, 0x1a), (0x11430c8, 0x24), (0x11430c8, 0x19),
        (0x11430c8, 0x3b), (0x11430c8, 0x3a), (0x11430c8, 0x39), (0x11430c8, 0x3d),
        (0x1141350, 0x26), (0x1141350, 0x1a), (0x1141350, 0x24), (0x1141350, 0x19),
        (0x1141058, 0x3b), (0x1141058, 0x3a), (0x1141058, 0x39), (0x1141058, 0x3d),
        (0x11401d8, 0x12), (0x11401d8, 0x23),
        (0x1143718, 0x12), (0x1143718, 0x23),
        (0x1140490, 0x23), (0x1140490, 0x12), (0x1140490, 0x27),
        (0x1143968, 0x23), (0x1143968, 0x18),
        *((bundle, tag) for bundle in NVDEC_HS_BUNDLES for tag in (0x31, 0x32, 0x0d, 0x0e)),
    ),
    "gm20x": ((0x11432b8, 0x23), (0x11432b8, 0x18)),
    "gp100": ((0x1143290, 0x23), (0x1143290, 0x18)),
    "gp10x": ((0x1143150, 0x23), (0x1143150, 0x18)),
    "gp104-runtime": (
        (0x1143150, 0x23), (0x1143150, 0x18), (0x1143150, 0x3d), (0x1143150, 0x39),
        (0x1143150, 0x3b), (0x1143150, 0x3a), (0x11401d8, 0x12), (0x11401d8, 0x23),
        (0x11413c0, 0x23), (0x11413c0, 0x18),
        (0x11410e8, 0x3d), (0x11410e8, 0x39), (0x11410e8, 0x3b), (0x11410e8, 0x3a),
    ),
}

# GP107 chip selector 0x21 binds _nv052098rm to the PMU image getter.
# _nv028614rm assigns the tagged layout and image and the direct LSF signature
# to the Falcon's +0x498, +0x488 and +0x4b0 slots, respectively.
GP107_PMU_BUNDLE = 0x1143768
GP107_PMU_RECORDS = (
    (0x12, 0x114f680, 0x3ac, 0x2a7, 0xb),
    (0x23, 0x114f698, 0x49500, 0x1ec50, 0xb),
    (0, 0x114b120, 0xc0, 0xc0, 2),
)
# GP107 SEC2 Falcon prepare selects bundle 0x11404c8. Its version-2
# signature names PMU firmware version 2; the older Linux firmware sig-1
# names PMU version 4. Keep the signed pair from the same NVIDIA driver build.
GP107_SEC2_BUNDLE = 0x11404c8
GP107_SEC2_RECORDS = (
    (0x23, 0x1153af0, 0x36100, 0x159d1, 0xb),
    (0x12, 0x1153b08, 0x290, 0x142, 0xb),
    (0x27, 0x1153b20, 0xc0, 0xc0, 2),
)
# The GP107 WPR manager also registers NVDEC (Falcon 4) and DPU (Falcon 1).
# The DPU image and loader share a bundle, whereas both signatures are
# separate records. The signature selection comes from NVIDIA's WPR nodes.
GP107_DPU_BUNDLE = 0x1146300
GP107_DPU_RECORDS = (
    (0x23, 0x114c278, 0x11d00, 0x8e7a, 0xb),
    (0x12, 0x114c290, 0x294, 0x159, 0xb),
    (0, 0x1147a60, 0xc0, 0xc0, 2),
)
GP107_NVDEC_RECORDS = (
    (0, 0x11471c0, 0x38300, 0x19a7a, 0xb),
    (0, 0x1147190, 0x16c, 0xac, 0xb),
    (0, 0x11475f8, 0xc0, 0xc0, 2),
)
# GP107 OBJACR+0x1f0 selects _nv016888rm. Its production and debug
# signatures and patch words are part of the exact same tagged bundle.
GP107_HS_ACR_BUNDLE = 0x1143150
GP107_HS_ACR_RECORDS = (
    (0x23, 0x114fcb0, 0x4300, 0x1d94, 0xb),
    (0x18, 0x114fcc8, 0x24, 0x1b, 0xb),
    (0x3d, 0x114fce0, 0x10, 0x10, 0xa),
    (0x39, 0x114fcf8, 0x10, 0x10, 0xa),
    (0x3b, 0x114fd10, 0x4, 0x4, 0xa),
    (0x3a, 0x114fd28, 0x4, 0x4, 0xa),
)
PACK_DIRECTORY = Path("nvidia-rs/580.178.04")
# OBJMSENC image and layout getters _nv046336rm and _nv046326rm.
GP107_NVENC_RECORDS = ((0, 0x114aca0, 110336, 59606, 11), (0, 0x114add8, 236, 79, 11))


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    existing_stat = None
    try:
        existing_stat = os.stat(path)
    except FileNotFoundError:
        pass
    fd, tmp = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        if existing_stat is not None:
            mode = stat.S_IMODE(existing_stat.st_mode)
            try:
                os.chown(tmp, existing_stat.st_uid, existing_stat.st_gid)
            except PermissionError:
                pass
        else:
            mode = 0o644
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _parse_elf_regions(source: bytes):
    e_shoff, = struct.unpack_from("<Q", source, 40)
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", source, 58)

    def _sh(idx):
        return struct.unpack_from("<IIQQQQIIQQ", source, e_shoff + idx * e_shentsize)

    shstr_off = _sh(e_shstrndx)[4]
    secs = {}
    for idx in range(e_shnum):
        s = _sh(idx)
        end = source.index(b"\0", shstr_off + s[0])
        secs[source[shstr_off + s[0]:end].decode()] = (idx, s)
    _, symtab = secs[".symtab"]
    sym_off, sym_ent = symtab[4], symtab[9]
    regions = {}
    for name, base in ((".data", 0x00f7e890), (".rodata", 0x0111d660)):
        idx, s = secs[name]
        regions[idx] = (base, source[s[4]:s[4] + s[5]])
    pointers = {}
    for rname, tname in ((".rela.data", ".data"), (".rela.rodata", ".rodata")):
        _, rs = secs[rname]
        tidx, _ = secs[tname]
        tbase = regions[tidx][0]
        for off in range(rs[4], rs[4] + rs[5], rs[9]):
            r_off, r_info, r_add = struct.unpack_from("<QQq", source, off)
            if (r_info & 0xffffffff) == 1:
                r_sym = r_info >> 32
                _, _, _, st_shndx, st_val, _ = struct.unpack_from(
                    "<IBBHQQ", source, sym_off + r_sym * sym_ent
                )
                if st_shndx in regions:
                    pointers[tbase + r_off] = regions[st_shndx][0] + st_val + r_add
    return regions, pointers


def pack_container(recs):
    hdr = 48 + 64 * len(recs)
    pay = bytearray()
    tbl = bytearray()
    for rec in recs:
        while (hdr + len(pay)) % 8:
            pay.append(0)
        rec["offset"] = hdr + len(pay)
        pay += rec["stored"]
        tbl += struct.pack("<8I", rec["descriptor"], rec["bundle"], rec["tag"],
                           rec["decoded_size"], rec["stored_bytes"], rec["flags"],
                           rec["offset"], 0)
        tbl += hashlib.sha256(rec["stored"]).digest()
    return (MAGIC + struct.pack("<II", 1, len(recs)) + bytes.fromhex(DIGEST)
            + bytes(tbl) + bytes(pay))


def record_manifest(records):
    return [
        {key: (f"{value:#x}" if key in ("descriptor", "bundle", "tag", "flags") else value)
         for key, value in record.items() if key != "stored"}
        | {"stored_sha256": hashlib.sha256(record["stored"]).hexdigest()}
        for record in records
    ]


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--rm-object", type=Path)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--family", choices=("gv100", *LEGACY_FAMILY_BUNDLES, "all"),
                           default="gv100",
                           help="target firmware family (default: gv100; all includes GP107 packs)")
    selection.add_argument("--gp107-pmu", dest="family", action="store_const", const="gp107-pmu",
                           help="extract the GP107 light-secure controller firmware")
    selection.add_argument("--gp107-acr", dest="family", action="store_const", const="gp107-acr",
                           help="extract the GP107 high-secure ACR load firmware")
    selection.add_argument("--gp107-nvenc", dest="family", action="store_const", const="gp107-nvenc",
                           help="extract the GP107 encoder image and layout")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--manifest", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true",
                      help="fail if the existing container or manifest would change")
    mode.add_argument(
        "--verify-pack",
        type=Path,
        default=None,
        help="check a container against the selected family without --rm-object; does not authenticate its contents",
    )
    return parser.parse_args(argv)


def _expected_family_spec(family: str):
    if family == "gv100":
        return (
            set(BUNDLES) | set(LATER_BUNDLES) | set(MINION_BUNDLES),
            set(DIRECT) | set(LATER_DIRECT) | set(UNLOAD_DIRECT) | set(MSENC_DIRECT)
            | set(GV100_BUNDLE_DIRECT),
            set(FAMILY_REQUIRED_TAGS["gv100"]),
        )
    if family in LEGACY_FAMILY_BUNDLES:
        bundles = set(LEGACY_FAMILY_BUNDLES[family])
        direct = set(FAMILY_DESCRIPTORS.get(family, ()))
        if 0x11432e0 in bundles:
            # acr_unload::loader_scratch_bytes / prepare_loader look up the PMU HS
            # boot loader header (0x114fb00) and code (0x114fb18) by descriptor ID.
            direct.update((0x114fb00, 0x114fb18))
        return (bundles, direct, set(FAMILY_REQUIRED_TAGS.get(family, ())))
    if family == "gp107-acr":
        groups = ((GP107_HS_ACR_BUNDLE, GP107_HS_ACR_RECORDS),)
    elif family == "gp107-pmu":
        groups = (
            (GP107_PMU_BUNDLE, GP107_PMU_RECORDS),
            (GP107_SEC2_BUNDLE, GP107_SEC2_RECORDS),
            (GP107_DPU_BUNDLE, GP107_DPU_RECORDS),
            (0, GP107_NVDEC_RECORDS),
        )
    elif family == "gp107-nvenc":
        groups = ((0, GP107_NVENC_RECORDS),)
    else:
        raise SystemExit(f"--verify-pack requires a single family, got {family!r}")
    return (
        {bundle for bundle, _ in groups if bundle},
        {ident for _, records in groups for _, ident, *_ in records},
        {(bundle, tag) for bundle, records in groups for tag, *_ in records if tag},
    )


def verify_pack(pack_path: Path, family: str) -> None:
    """Check internal consistency and required records, not authenticity or provenance."""
    expected_bundles, expected_direct, expected_tagged = _expected_family_spec(family)
    if not pack_path.is_file():
        raise SystemExit(f"firmware pack not found: {pack_path}")
    blob = pack_path.read_bytes()
    if len(blob) < 48:
        raise SystemExit(f"firmware pack truncated header: {pack_path}")
    if blob[:8] != MAGIC:
        raise SystemExit(f"firmware pack bad magic: {pack_path}")
    version, count = struct.unpack_from("<II", blob, 8)
    if version != 1 or blob[16:48] != bytes.fromhex(DIGEST):
        raise SystemExit(f"firmware pack version or source digest mismatch: {pack_path}")
    if count == 0 or count > MAX_RECORDS:
        raise SystemExit(
            f"firmware pack invalid record count {count} (expected 1..={MAX_RECORDS}): {pack_path}"
        )
    table_end = 48 + 64 * count
    if table_end > len(blob):
        raise SystemExit(f"firmware pack truncated record table: {pack_path}")
    seen_bundles = set()
    seen_tagged = set()
    seen_descriptors = set()
    payload_ranges = []
    for index in range(count):
        off = 48 + 64 * index
        descriptor_id, bundle, tag, decoded_size, stored_bytes, flags, pay_off, reserved = (
            struct.unpack_from("<8I", blob, off)
        )
        stored_sha256 = blob[off + 32 : off + 64]
        if reserved != 0 or pay_off < table_end or (pay_off % 8) != 0:
            raise SystemExit(f"firmware pack invalid record header at {index}: {pack_path}")
        if pay_off + stored_bytes > len(blob):
            raise SystemExit(f"firmware pack payload overflow at {index}: {pack_path}")
        if decoded_size == 0 or stored_bytes == 0:
            raise SystemExit(f"firmware pack empty record at {index}: {pack_path}")
        if (flags & 1) == 0 and decoded_size != stored_bytes:
            raise SystemExit(
                f"firmware pack stored-only size mismatch at {index} "
                f"(decoded={decoded_size}, stored={stored_bytes}): {pack_path}"
            )
        if descriptor_id in seen_descriptors:
            raise SystemExit(
                f"firmware pack duplicate descriptor {descriptor_id:#x} at {index}: {pack_path}"
            )
        payload_ranges.append(
            (pay_off, pay_off + stored_bytes, index, stored_sha256, flags, decoded_size)
        )
        if bundle != 0:
            seen_bundles.add(bundle)
            seen_tagged.add((bundle, tag))
        seen_descriptors.add(descriptor_id)
    # Reject overlapping or repeated payload ranges before hashing so malformed
    # packs cannot amplify SHA-256 work by up to MAX_RECORDS times the file size.
    payload_ranges.sort()
    prev_end = 0
    prev_index = -1
    for start, end, index, _, _, _ in payload_ranges:
        if start < prev_end:
            raise SystemExit(
                f"firmware pack overlapping payload ranges at {prev_index} and {index}: {pack_path}"
            )
        prev_end = end
        prev_index = index
    view = memoryview(blob)
    for start, end, index, stored_sha256, flags, decoded_size in payload_ranges:
        payload = view[start:end]
        if hashlib.sha256(payload).digest() != stored_sha256:
            raise SystemExit(f"firmware pack payload digest mismatch at {index}: {pack_path}")
        if flags & 1:
            # Real 580.178.04 descriptors carry metadata in higher flag bits (e.g. 0x2, 0xa, 0xb);
            # matching firmware_unpack::unpack, bit 0 selects raw DEFLATE and trailing bytes are ignored.
            inflater = zlib.decompressobj(-15)
            decoded_len = 0
            pos = 0
            try:
                while not inflater.eof and decoded_len <= decoded_size:
                    pending = payload[pos : pos + 65536]
                    if not pending:
                        break
                    pos += len(pending)
                    while not inflater.eof and decoded_len <= decoded_size:
                        chunk_limit = min(65536, decoded_size - decoded_len + 1)
                        chunk = inflater.decompress(pending, chunk_limit)
                        decoded_len += len(chunk)
                        pending = inflater.unconsumed_tail
                        if not pending and not chunk:
                            break
            except zlib.error as exc:
                raise SystemExit(
                    f"firmware pack invalid compressed payload at {index}: {pack_path}: {exc}"
                ) from exc
            if not inflater.eof or decoded_len != decoded_size:
                raise SystemExit(
                    f"firmware pack compressed size mismatch at {index} "
                    f"(decoded={decoded_len}, expected={decoded_size}, eof={inflater.eof}): {pack_path}"
                )
    missing_bundles = sorted(expected_bundles - seen_bundles)
    # Match Pack::descriptor(), which looks up by descriptor ID regardless of
    # whether the extractor emitted it via a bundle (e.g. gp100 0x114f6b0/0x114f6c8).
    missing_direct = sorted(expected_direct - seen_descriptors)
    if family == "gv100":
        # nvdec_hs_run::image_tags selects by image alone for each REG_21644 state.
        # A missing layout for a selected image never triggers fallback.
        for bundle in NVDEC_HS_BUNDLES:
            for image, layout in ((0x24, 0x19), (0x26, 0x1a)):
                if (bundle, image) not in seen_tagged:
                    image, layout = 0x23, 0x18
                expected_tagged.add((bundle, image))
                expected_tagged.add((bundle, layout))
    missing_tagged = sorted(expected_tagged - seen_tagged)
    if missing_bundles or missing_direct or missing_tagged:
        raise SystemExit(
            f"firmware pack {pack_path} missing required {family} records "
            f"(bundles={[hex(x) for x in missing_bundles]}, "
            f"direct={[hex(x) for x in missing_direct]}, "
            f"tagged={[(hex(b), hex(t)) for b, t in missing_tagged]})"
        )


def main(argv=None) -> int:
    arguments = parse_args(argv)
    if arguments.verify_pack is not None:
        verify_pack(arguments.verify_pack, arguments.family)
        print("warning: embedded hashes check consistency; this does not authenticate the firmware", file=sys.stderr)
        return 0
    if arguments.rm_object is None:
        arguments.rm_object = next(
            (p for p in DEFAULT_OBJECT_CANDIDATES if p.exists()), DEFAULT_OBJECT_CANDIDATES[0]
        )
    gp107_only = arguments.family in ("gp107-pmu", "gp107-acr", "gp107-nvenc")
    default_name = arguments.family if gp107_only else "gv100"
    if arguments.out is None:
        arguments.out = ROOT / "target/firmware" / PACK_DIRECTORY / f"{default_name}.fw"
    if arguments.manifest is None:
        arguments.manifest = (
            ROOT / "target/firmware" / PACK_DIRECTORY / f"{default_name}.json"
            if gp107_only else ROOT / "reports/gv100-firmware-pack.json"
        )
    legacy_outputs = {
        family: arguments.out.parent / f"{family}.fw"
        for family in LEGACY_FAMILY_BUNDLES
        if arguments.family in (family, "all")
    }
    outputs = dict(legacy_outputs)
    if arguments.family in ("gv100", "all"):
        outputs.update(gv100=arguments.out, manifest=arguments.manifest)
    if arguments.family == "all":
        for family in ("gp107-acr", "gp107-pmu", "gp107-nvenc"):
            outputs[family] = arguments.out.parent / f"{family}.fw"
            outputs[f"{family}-manifest"] = arguments.out.parent / f"{family}.json"
    elif gp107_only:
        outputs.update(gp107=arguments.out, manifest=arguments.manifest)
    destinations = {}
    for name, path in outputs.items():
        # os.replace replaces the final symlink itself. A directory link
        # may be needed to reach the RM object even if its final component
        # resolves outside that directory.
        if not arguments.check and path.is_dir():
            raise SystemExit(f"output path conflict: {name} ({path}) is a directory")
        destination = path.resolve()
        for previous, other in destinations.items():
            if destination == other or destination in other.parents or other in destination.parents:
                raise SystemExit(f"output path conflict: {name} ({path}) and {previous} ({other})")
        destinations[name] = destination

    # The installer retries other object candidates on an input error only.
    if not arguments.rm_object.is_file():
        print(f"kernel object not found: {arguments.rm_object}\n{FETCH_HINT}", file=sys.stderr)
        return 3
    try:
        source_path = arguments.rm_object.resolve()
        if not arguments.check:
            for name, destination in destinations.items():
                if (source_path in destination.parents or destination in source_path.parents
                        or (destination.exists() and destination.samefile(source_path))):
                    raise SystemExit(f"output path conflict: {name} ({destination}) and RM source ({source_path})")
        source = arguments.rm_object.read_bytes()
    except (OSError, RuntimeError) as error:
        print(f"cannot read kernel object: {error}\n{FETCH_HINT}", file=sys.stderr)
        return 3
    if hashlib.sha256(source).hexdigest() != DIGEST:
        print(
            "the kernel object is not the 580.178.04 build this list was recovered from: "
            f"{arguments.rm_object}\n{FETCH_HINT}",
            file=sys.stderr,
        )
        return 3
    regions, pointers = _parse_elf_regions(source)

    def read(address, length):
        for base, data in regions.values():
            if base <= address and address + length <= base + len(data):
                return bytes(data[address - base:address - base + length])
        raise SystemExit(f"{address:#x}+{length:#x} is outside the object's data sections")

    def word(address):
        return struct.unpack("<I", read(address, 4))[0]

    def descriptor(offset, bundle=0, tag=0):
        decoded_size, stored_bytes = word(offset), word(offset + 4)
        flags = word(offset + 0x10)
        stored = read(pointers[offset + 8], stored_bytes)
        if flags & 1:
            inflater = zlib.decompressobj(-15)
            decoded = inflater.decompress(stored)
            consumed = stored_bytes - len(inflater.unused_data)
        else:
            decoded, consumed = stored, stored_bytes
        # The original pads primary outputs to 256 bytes; only the prefix is produced here.
        if len(decoded) > decoded_size:
            raise SystemExit(f"descriptor {offset:#x} decodes past its declared size")
        return {"descriptor": offset, "bundle": bundle, "tag": tag, "decoded_size": decoded_size,
                "stored_bytes": stored_bytes, "flags": flags, "stored": stored,
                "consumed": consumed, "produced": len(decoded),
                "decoded_sha256": hashlib.sha256(decoded).hexdigest()}

    def gp107_bundle_records(bundle, tag_count):
        if word(bundle) != tag_count:
            raise SystemExit(f"GP107 bundle {bundle:#x} has an unexpected number of tags")
        records = []
        for index in range(tag_count):
            entry = bundle + 8 + 16 * index
            records.append(descriptor(pointers[entry + 8], bundle, word(entry)))
        return records


    def checked_gp107_records(records, expected):
        fields = ("tag", "descriptor", "decoded_size", "stored_bytes", "flags")
        actual = tuple(tuple(record[field] for field in fields) for record in records)
        if actual != expected:
            raise SystemExit("GP107 firmware records differ from the selected descriptors")
        if any(record["produced"] != record["decoded_size"] for record in records):
            raise SystemExit("GP107 firmware has an unexpected decoded size")
        return records


    def gp107_pmu_records():
        records = gp107_bundle_records(GP107_PMU_BUNDLE, 2)
        records.append(descriptor(GP107_PMU_RECORDS[-1][1]))
        records += gp107_bundle_records(GP107_SEC2_BUNDLE, 3)
        records += gp107_bundle_records(GP107_DPU_BUNDLE, 2)
        records.append(descriptor(GP107_DPU_RECORDS[-1][1]))
        records.extend(descriptor(offset) for _, offset, *_ in GP107_NVDEC_RECORDS)
        return checked_gp107_records(
            records, GP107_PMU_RECORDS + GP107_SEC2_RECORDS + GP107_DPU_RECORDS + GP107_NVDEC_RECORDS,
        )


    def build_gp107_pack(name, records, out_path, manifest_path):
        blob = pack_container(records)
        gp107_manifest = {
            "source_sha256": DIGEST,
            "container": (PACK_DIRECTORY / f"{name}.fw").as_posix(),
            "container_bytes": len(blob),
            "container_sha256": hashlib.sha256(blob).hexdigest(),
            "records": record_manifest(records),
        }
        manifest_text = json.dumps(gp107_manifest, indent=1) + "\n"
        if arguments.check:
            if (not out_path.is_file() or out_path.read_bytes() != blob
                    or not manifest_path.is_file() or manifest_path.read_text() != manifest_text):
                raise SystemExit(f"the {name} firmware container or manifest is stale")
        else:
            _atomic_write_bytes(out_path, blob)
            _atomic_write_bytes(manifest_path, manifest_text.encode("utf-8"))
        print(f"{name}.fw: {len(records)} records, {len(blob)} bytes, "
              f"sha256 {gp107_manifest['container_sha256']}")

    gp107_records = {
        "gp107-acr": lambda: checked_gp107_records(
            gp107_bundle_records(GP107_HS_ACR_BUNDLE, 6), GP107_HS_ACR_RECORDS,
        ),
        "gp107-pmu": gp107_pmu_records,
        "gp107-nvenc": lambda: checked_gp107_records(
            [descriptor(ident) for _, ident, *_ in GP107_NVENC_RECORDS],
            GP107_NVENC_RECORDS,
        ),
    }
    if gp107_only:
        build_gp107_pack(arguments.family, gp107_records[arguments.family](),
                         arguments.out, arguments.manifest)
        return 0

    records = []
    seen = {}
    for bundle in BUNDLES:
        for index in range(word(bundle)):
            entry = bundle + 8 + 16 * index
            record = descriptor(pointers[entry + 8], bundle, word(entry))
            records.append(record)
            seen[record["descriptor"]] = record
    for offset in DIRECT:
        if offset not in seen:
            records.append(descriptor(offset))
            seen[offset] = records[-1]
    for bundle in LATER_BUNDLES:
        for index in range(word(bundle)):
            entry = bundle + 8 + 16 * index
            if pointers[entry + 8] in seen:
                raise SystemExit(f"bundle {bundle:#x} repeats descriptor {pointers[entry + 8]:#x}")
            records.append(descriptor(pointers[entry + 8], bundle, word(entry)))
            seen[records[-1]["descriptor"]] = records[-1]
    for offset in LATER_DIRECT:
        if offset in seen:
            raise SystemExit(f"descriptor {offset:#x} is already selected")
        records.append(descriptor(offset))
        seen[offset] = records[-1]

    for offset in UNLOAD_DIRECT:
        if offset in seen:
            raise SystemExit(f"descriptor {offset:#x} is already selected")
        records.append(descriptor(offset))
        seen[offset] = records[-1]
    for offset in MSENC_DIRECT:
        if offset in seen:
            raise SystemExit(f"descriptor {offset:#x} is already selected")
        records.append(descriptor(offset))
        seen[offset] = records[-1]
    for bundle in MINION_BUNDLES:
        for index in range(word(bundle)):
            entry = bundle + 8 + 16 * index
            if pointers[entry + 8] in seen:
                raise SystemExit(f"bundle {bundle:#x} repeats descriptor {pointers[entry + 8]:#x}")
            records.append(descriptor(pointers[entry + 8], bundle, word(entry)))
            seen[records[-1]["descriptor"]] = records[-1]
    if [pointers[0x11432e0 + 8 + 16 * index + 8] for index in range(word(0x11432e0))] != [
            0x114fb00, 0x114fb18] or [word(0x11432e0 + 8 + 16 * index) for index in range(2)] != [
                0x12, 0x23]:
        raise SystemExit("bundle 0x11432e0 is not the PMU boot loader pair")

    container = pack_container(records)
    manifest = {
        "source_sha256": DIGEST,
        "container": "nvidia-rs/580.178.04/gv100.fw",
        "container_bytes": len(container),
        "container_sha256": hashlib.sha256(container).hexdigest(),
        "previous_container": {
            "records": 59, "bytes": 93476,
            "sha256": "d0cc11446bf4c2422a47845216535f001fa51b868f541d54d9fbd3fbf28cb4e6",
            "note": "Container before the NVDEC HS (both bundles), NVDEC LS, PMU LS and SEC2 LS records were "
                    "appended. Its 59 records are the first 59 of this one with the same "
                    "descriptor, bundle, tag, sizes, flags and stored hashes; only their payload "
                    "offsets moved because the record table grew.",
        },
        "container_of_77_records": {
            "records": 77, "bytes": 407461,
            "sha256": "e4609de4e540648ac2c008d953229f952c9fdae984fb4dc11a76e0e5afa8d8f3",
            "note": "Container before the NVDEC LS descriptor, the NVDEC LS signature and the PMU LS "
                    "signature were appended for the WPR image builder. Its 77 records are the "
                    "first 77 of this one, unchanged except for their payload offsets.",
        },
        "container_of_80_records": {
            "records": 80, "bytes": 408216,
            "sha256": "949c532bc7579b7c1b2c57741f34019fea48967b4456f2a3a6aae0b6b5dd741a",
            "note": "Container before the header of the PMU HS boot loader (descriptor 0x114fb00) "
                    "was appended for the ACR unload. Its 80 records are the first 80 of this one, "
                    "unchanged except for their payload offsets.",
        },
        "scope": "Stored bytes of the selected packed firmware descriptors, copied unchanged from "
                 "the original kernel object's read-only data. Payloads remain packed and their "
                 "authenticity is established only by the GPU.",
        "records": record_manifest(records),
    }
    manifest_text = json.dumps(manifest, indent=1) + "\n"

    def build_legacy_pack(family_name, out_path):
        fam_records = []
        fam_seen = {}
        for bundle in LEGACY_FAMILY_BUNDLES[family_name]:
            for index in range(word(bundle)):
                entry = bundle + 8 + 16 * index
                desc_addr = pointers[entry + 8]
                if desc_addr in fam_seen:
                    continue
                rec = descriptor(desc_addr, bundle, word(entry))
                fam_records.append(rec)
                fam_seen[desc_addr] = rec
        fam_records.extend(descriptor(address) for address in FAMILY_DESCRIPTORS.get(family_name, ())
                           if address not in fam_seen)
        blob = pack_container(fam_records)
        if arguments.check:
            if not out_path.exists() or out_path.read_bytes() != blob:
                raise SystemExit(f"the {family_name}.fw firmware container is missing or stale: {out_path}")
        else:
            _atomic_write_bytes(out_path, blob)
        print(f"{family_name}.fw: {len(fam_records)} records, {len(blob)} bytes, "
              f"sha256 {hashlib.sha256(blob).hexdigest()}")

    if arguments.family in ("gv100", "all"):
        if arguments.check:
            if (not arguments.out.exists() or arguments.out.read_bytes() != container
                    or not arguments.manifest.exists()
                    or arguments.manifest.read_text() != manifest_text):
                raise SystemExit("the firmware container or manifest is stale")
        else:
            _atomic_write_bytes(arguments.out, container)
            _atomic_write_bytes(arguments.manifest, manifest_text.encode("utf-8"))
        print(f"{len(records)} records, {len(container)} bytes, sha256 {manifest['container_sha256']}")

    for family, path in legacy_outputs.items():
        build_legacy_pack(family, path)
    if arguments.family == "all":
        for name, load_records in gp107_records.items():
            build_gp107_pack(name, load_records(), arguments.out.parent / f"{name}.fw",
                             arguments.out.parent / f"{name}.json")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
