#!/usr/bin/env python3
"""Private oracle input for the Maxwell CSTEP/BOOST decoders. Nothing is committed.

Input: the JSON stream written by the stock-parser runner (a harness outside
this tree that executes the original 580.178.04 `_nv050980rm`,
`_nv000243rm` and `_nv051018rm` in Unicorn on a VBIOS image), for example

    $PY run_round2_stock_parser.py IMAGE [IMAGE ...] > stock.json

where `$PY` is a python with unicorn and capstone.

Each document names its image. This tool re-reads the image, checks its SHA-256
against the document, copies out the two table byte ranges (`0x404` BOOST,
`0x408` CSTEP) and writes them with stock's output to a local text file. The
stock object's SHA-256 is verified against the pinned value at generation time
only: the oracle file records no stock hash and the test does not re-check it.

What a third party needs: the runner is NOT in this tree, and the tool accepts
only the pinned stock object (it is not a ready-to-run reproduction). The JSON
stream holds one document per image with the fields `image` (path), `sha256`,
`family`, `subsystem`, `image_base` (hex), `objvbios_stored` (map with the
"0x404" and "0x408" BIT offsets) and `parsed_arrays` with the keys
`cstep_index_records_8byte_hex`, `cstep_entries_28byte_hex` and
`boost_records_16byte_hex`. Then

    NV_RS_CSTEP_ORACLE=/path/oracle.txt cargo test -p nv-rs-core --lib \\
        private_oracle_matches_stock_parser_output

compares the decoders with stock's output (the test is skipped when the
variable is unset). The file holds table bytes of the images: keep it out of
the repository. When the JSON, an image or the stock object is not configured
this tool prints "skipped" and exits 0.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path

STOCK_OBJECT_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"


def read_documents(path: Path) -> list[dict]:
    decoder = json.JSONDecoder()
    source = path.read_text()
    documents = []
    offset = 0
    while offset < len(source):
        while offset < len(source) and source[offset].isspace():
            offset += 1
        if offset == len(source):
            break
        document, offset = decoder.raw_decode(source, offset)
        documents.append(document)
    return documents


def table_bytes(document: dict) -> tuple[bytes, bytes]:
    """(cstep, boost) table bytes of the image, b'' when absent."""
    raw = Path(document["image"]).read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    if digest != document["sha256"]:
        raise SystemExit(f"{document['image']}: sha256 {digest} != recorded {document['sha256']}")
    base = int(document["image_base"], 16)
    stored = document["objvbios_stored"]

    return extract_tables(raw, base, stored)


def extract_tables(raw: bytes, base: int, stored: dict) -> tuple[bytes, bytes]:
    """Extract CSTEP and BOOST bytes from synthetic or image bytes."""

    def at(key: str) -> int | None:
        value = stored.get(key)
        if value is None:
            return None
        offset = int(value, 16) if isinstance(value, str) else int(value)
        return offset or None

    cstep = boost = b""
    off = at("0x408")
    if off is not None:
        t = raw[base + off:]
        header, index_size, index_count, entry_size, entry_count = t[1], t[2], t[3], t[4], t[5]
        cstep = t[: header + index_size * index_count + entry_size * entry_count]
    off = at("0x404")
    if off is not None:
        t = raw[base + off:]
        version = t[0]
        if version == 0x10:
            header, row_size, rows = t[1], t[2], t[3]
            boost = t[: header + rows * row_size]
        elif version == 0x11:
            header, row_size, sub_size, sub_count, rows = t[1], t[2], t[3], t[4], t[5]
            boost = t[: header + rows * (row_size + sub_size * sub_count)]
        else:
            # An unsupported version must not pass as "no BOOST table": the decoder's
            # refusal of it would then never be compared with stock.
            raise SystemExit(f"BOOST table version {version:#04x} is not 0x10 or 0x11")
    return cstep, boost


def generate(documents: list[dict], stock_object: Path) -> str:
    digest = hashlib.sha256(stock_object.read_bytes()).hexdigest()
    if digest != STOCK_OBJECT_SHA256:
        raise SystemExit(f"{stock_object}: sha256 {digest} is not the pinned stock object")
    lines = []
    for item in documents:
        arrays = item["parsed_arrays"]
        cstep, boost = table_bytes(item)
        lines.append(f"image {item['family']} {item['sha256']} {item.get('subsystem')}")
        lines.append(f"cstep_table={cstep.hex()}")
        lines.append(f"boost_table={boost.hex()}")
        for key, name in (
            ("cstep_index_records_8byte_hex", "index"),
            ("cstep_entries_28byte_hex", "entry"),
            ("boost_records_16byte_hex", "boost"),
        ):
            lines.extend(f"{name}={value}" for value in arrays[key])
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("stock_json", type=Path, help="JSON stream written by the stock-parser runner")
    parser.add_argument("--output", type=Path, required=True, help="local oracle file (do not commit)")
    parser.add_argument(
        "--stock-object",
        type=Path,
        default=Path(os.environ.get("NV_KERNEL_O_BINARY", "nv-kernel.o_binary")),
    )
    args = parser.parse_args()
    if not args.stock_json.exists() or not args.stock_object.exists():
        print("skipped: stock JSON or stock object not configured")
        return 0
    try:
        text = generate(read_documents(args.stock_json), args.stock_object)
    except FileNotFoundError as error:
        print(f"skipped: image not available ({error.filename})")
        return 0
    args.output.write_text(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
