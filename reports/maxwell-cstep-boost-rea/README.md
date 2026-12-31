# Maxwell CSTEP 1.0 / BOOST 1.x tables and stock step selection

Stock reference: NVIDIA Linux 580.178.04 `nv-kernel.o_binary` (SHA-256
`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`).
Code: `src/nvidia/src/gpu/maxwell_cstep_boost.rs`. No caller exists; nothing in
the running driver changes. Evidence tags: **[D]** stock disassembly,
**[E]** stock code executed in Unicorn, **[O]** observed on one board,
**[I]** inference. Addresses are stock `.text` addresses.

## What is derived

### Table pointers and layout [D]

BIT `P` v2 supplies BOOST at OBJVBIOS `+0x404` and CSTEP at `+0x408`.
`_nv050986rm` calls `_nv000243rm(GPU, Perf+0x1b78, Perf+0x1b88)` for BOOST
and `_nv051018rm` -> `_nv000249rm(GPU, Perf+0x1b98)` for CSTEP. The caller of
the decoders resolves the pointers; the decoders take a ROM slice and an
offset.

CSTEP, `_nv013094rm` (`0x063ed360`) + `_nv000249rm` (`0x063f1080`):

- Header: byte 0 version must be `0x10` (else `0x56`, `0x063ed3a8`); byte 1
  header size: below 6 is `0x25`, 6 reads `"6b"`, 7 and 8 read `"7b"`, 9 and
  above read `"9b"` (`0x063ed3b4`-`0x063ed400`). Bytes 2..5: index record
  size, index count, entry record size, entry count. Byte 6 defaults to 0 and
  bytes 7/8 to `0xff` when the format does not read them (`0x063ed386`);
  bytes 7 and 8 are copied to the Perf CSTEP block (`0x063f116a`-`0x063f1176`).
- `_nv000249rm` order: index count above `0x50` is `0x25` (`0x063f1179`); an
  index count of 0 or an entry count of 0 returns success and keeps nothing
  (`0x063f1182`-`0x063f118b`); index size below 4 is `0x25` (`0x063f118d`);
  the index records are read (`"1w2b"`: word, byte, byte); entry size below 5
  is `0x25` (`0x063f13c0`); the entries are read (`"1w3b"`: word, three bytes).
  Entry count has no upper bound; sizes above the minimum are strides.
  Index record `i` is at `table + header + index_size*i`, entry `i` at
  `table + header + index_size*index_count + entry_size*i`
  (`0x063f11ef`-`0x063f1208`, `0x063f143c`-`0x063f1464`).
- Entry record written (28 bytes, `0x063f1400`-`0x063f14cb`): `+0x00` = word
  x 1000; `+0x04` = byte 2 as 0 -> 0, 1 -> 1, else x 1000; `+0x08` = 0, OR 1
  when `byte3 & 3 == 1`, OR 2 when `== 2`; `+0x0d` = 1; `+0x10` = 0; `+0x14` = 2;
  `+0x15` = byte 4 (voltage-map index). Other bytes are not written.
- Index record normalised (`_nv013014rm` `0x063eef50`, `_nv000249rm`
  `0x063f11c8`-`0x063f11d9`): first dword = mapped(`word & 0x1f`) | (key byte
  of `(word >> 5) & 0x1f`) << 8, where the key byte is `15 - n` for `n <= 15`,
  `0x10` for 16, `0xff` above (`0x063eefb5`-`0x063eefe8`); byte `+4` = raw byte
  2; byte `+5` = raw byte 3 + 1. `low5 == 0x10`, a failed mapping or a mapping
  to 0 gives the sentinel first dword `0x8100`, byte `+4` 0, byte `+5` 1
  (`0x063eef7f`-`0x063eef91`, `0x063f124d`-`0x063f1255`). The mapping
  `_nv000177rm` depends on the GPU's descriptor selector and is not decoded.
  `_nv015102rm` (`0x069ffb50`-`0x069ffbd8`) reorders the records by a walk whose `JA` at `0x069ffb8d` continues while the earlier first dword is above the current one. The instructions at `0x069ffb9f`-`0x069ffbc1` perform a single swap: copy the record at the insertion point to the current slot, then write the saved current record (first dword + word) at the insertion point. They do not shift intervening records, so this is not an insertion sort. This reading is decided by the instructions; the descending stable insertion-sort reading is refuted. The executed GM200 order `0x0d, 0x080d, 0x050d, 0x020d, 0x1007, 0x8100` is consistent with the single-swap reading. The emulation over six image record orders is a local result without a committed script or inputs.

BOOST, `_nv000243rm` (`0x063e2c70`):

- Header "2b": version `0x10` needs header size exactly 4 (else `0x25`) and
  reads bytes `row_size`, `row_count` (bytes 2, 3); version `0x11` needs
  header size at least 6 and reads row size, subentry size, subentry count,
  row count (bytes 2..5); any other version is `0x56`. Row count 0 returns
  success before the size checks. Row size below 6 is `0x25`; subentry size
  0 is allowed (no subentries), otherwise below 6 is `0x25`.
- Row `i` is at `table + header + i*(row_size + sub_size*sub_count)`, read as
  `"3w"` (word0, min MHz, max MHz); subentry `j` at `row + row_size +
  sub_size*j`, read as `"2b2w"`.
- Emitted row (16 bytes): key dword = (`_nv000178rm(word0 >> 5 & 0x1f)` low
  byte) << 8 | mapped(`word0 & 0x1f`); `+4` = min x 1000; `+8` = max x 1000;
  `+0xc/+0xd` = domain-span bytes from the runtime class-3 domains. A row is
  skipped when `word0 & 0x1f == 0x10` or `_nv000177rm` fails or maps to 0
  (`0x063e312d`-`0x063e315a`). Rows are inserted ordered by (key dword, min).
  Subentries only update the runtime domain descriptors (`0x063e3254`-`0x063e3299`).
- These rows are `*(Perf+0x1b80)`. `_nv050986rm` later rebuilds that array
  (`0x069d3311`-`0x069d352b`) keeping the rows of each domain/P-state key and
  writing bytes `+0xe/+0xf` (CSTEP entry range) from the CSTEP index record
  (`_nv051009rm`).

### The selection `_nv051013rm` [D; no success, range choice or output executed]

`_nv051013rm(GPU, Perf, out, pstate, domain_kind, request_khz)` (`0x06a00160`):

1. Scan `Perf+0x1bc0` (stride `0x168`, count `Perf+0x1bb8`) for the first
   record whose dword 0 equals the kind; none (or count 0): `0x52`
   (`0x06a002c8`). The block for the pair is `Perf+0x1bc8+0x168*d+0x20*(p+1)`.
2. `target = request - [block+0x10]` (32-bit wrap, `0x06a001ee`); if `(int32)
   target < (int32) [block+4]` then `target = [block+4]` (`CMOVL`,
   `0x06a001fc`); if `(uint32) target > 500` then `target -= 500` (`CMOVA`,
   `0x06a0020e`). (Ours, not stock: if no block exists for the requested
   P-state, `BlockMissing` is returned before this arithmetic; stock has no
   block-existence test.)
3. `_nv050418rm(GPU, Perf, &row, d, p, target)` (`0x069ff3e0`), in order: `0x4a`
   if `[[Perf+0x380]+0x190]` (0xb when there is no collection) is below `p`
   (unsigned, `0x069ff40f`); `0x52` if `d == 0` or `d >= count`
   (`0x069ff418`-`0x069ff427`; the `d >= count` half cannot hold on this path,
   because the scan at `0x06a00194`-`0x06a001b1` only yields `d < count`); `0x4a` if there is no collection or its value
   is `0xb` (`0x069ff42d`-`0x069ff444`); `0x4a` if block byte `+1` (end) is 0
   (`0x069ff464`); `first = block byte +0`. With `last = end - 1` (signed): if
   `first >= last` the row is `first` (an `end <= first` range is logged at
   `0x069ff550` and continues the same way); else the first row in
   `first..last` whose dword `+8` (max kHz) is `>= target` (unsigned), else
   `last` (the last row is returned without being compared) (`0x069ff488`-`0x069ff4b0`).
4. Row `r` supplies the CSTEP entry range: `first = r[+0xe]`, `end = r[+0xf]`
   (`0x06a00231`-`0x06a00247`); same rule over the entries' `+0x00` kHz
   (`0x06a002bc`: unsigned below continues), entry `last` is returned without
   being compared, and `first >= last` returns entry `first`
   (`0x06a0024e`).
5. The 16 bytes at entry `+0x0c..+0x1c` are copied to the output
   (`0x06a00260`-`0x06a00278`): `[0,1,0,0,0,0,0,0,2,map,0,...]`.
   `_nv060798rm` (`0x06b39460`) then returns `0x56` if `[Volt+0x152] != 0`
   (checked first), else writes byte 0 = 1 for kind 13 or 3 for kind 7, and
   returns `0x56` for any other kind.

## What the code does

- `decode_cstep10` / `decode_boost` accept exactly the shapes above and
  reject with `TableError`; `TableError::stock_status` gives stock's status
  for the stock rejections. `Truncated` (a record described by the header is
  not inside the supplied bytes) and `PromWindow` (table or record beyond the
  1 MiB PROM window) are local refusals, not stock statuses; stock's reader
  has its own failure statuses, which are not modelled. Check order follows
  stock where reads are lazy; stock reads record by record, the decoder checks
  the extent of the index and entry regions once after the corresponding size
  check. For malformed inputs the decoder's first error can differ from
  stock's only where one side's error is a read failure: stock's reader
  statuses (`_nv060179rm`) are not modelled, so for example a table too short
  for its header read reports `Truncated`/`Version` here and the reader's
  status there.
- The tables are views: records are read on demand, in ROM order, in the
  fields stock reads. Index records and BOOST rows expose the raw words plus
  the pure parts of stock's normalisation (key byte, end byte, `low5`). The
  selector-dependent mapping `_nv000177rm` is not implemented, so the decoder
  does not state which rows or index records stock skips beyond `low5 == 0x10`.
- `select_cstep` takes the pieces of the Perf object the selection reads
  (`PerfSelectionState`) and applies steps 1-5 in stock's order. Out-of-range
  `p`, BOOST row or entry index are local refusals (`BlockMissing`,
  `BoostRowMissing`, `EntryMissing`), where stock would read other memory.
  How Perf gets built (`_nv050980rm`, `_nv050986rm`, `_nv050366rm`) is not
  implemented: the caller supplies the blocks, rows and limit.

## Executed stock parser [E]

External local runner (not in this submission): `run_round2_stock_parser.py`; it
executes `_nv050980rm`, `_nv000243rm`, `_nv051018rm` from the stock object in
Unicorn on a mapped image). Re-run on 2026-12-19 on seven images; the JSON is
turned into a local oracle file by `tools/maxwell_cstep_private_oracle.py`, which
re-reads each image, checks its SHA-256 and the stock object's, and writes the
two table byte ranges beside stock's output. **That file is not committed and
no image or table bytes are in the repository**: the comparison is a private
oracle, run with `NV_RS_CSTEP_ORACLE=<file> cargo test -p nv-rs-core --lib
private_oracle_matches_stock_parser_output`. The test skips only when
`NV_RS_CSTEP_ORACLE` is unset. The generator skips if its JSON or stock object
is missing, or an image is unavailable; skipped generation leaves existing
output untouched, so remove stale output before retrying. The stock object's
SHA-256 is checked **at generation time only**: the oracle file records no
stock hash and the test does not re-check it.

Using the tool needs the runner's JSON stream, which is not in this tree: one
document per image with `image` (path), `sha256`, `family`, `subsystem`,
`image_base` (hex), `objvbios_stored` (map with the `"0x404"` and `"0x408"`
BIT offsets), and `parsed_arrays` with `cstep_index_records_8byte_hex`,
`cstep_entries_28byte_hex` and `boost_records_16byte_hex`. The runner is
external, and the tool accepts only the pinned stock object above; it is not a
ready-to-run reproduction.

| Device (local oracle input) | Family | Subsystem / BIOS | CSTEP status/indexes/entries | BOOST status/rows (ROM rows) |
|---|---|---|---|---|
| `10de:1380` | GM107 | 3842:3751 / 82.07.32.00.50 | 0 / 4 / 65 | 0 / 2 (4) |
| `10de:17c8` | GM200 | 1043:854b / 84.00.36.00.47 | 0 / 6 / 79 | 0 / 5 (6) |
| `10de:1347` | GM108 | 1043:1a6d / 82.08.47.00.0F | 0 / 4 / 68 | 0 / 3 (4) |
| `10de:1391` | GM107 | 1043:178d / 82.07.47.00.05 | 0 / 4 / 68 | 0 / 3 (4) |
| `10de:13c0` | GM204 | 1462:3170 / 84.04.2F.00.18 | 0 / 6 / 79 | 0 / 5 (6) |
| `10de:1401` | GM206 | 3842:3966 / 84.06.14.00.62 | 0 / 6 / 81 | 0 / 5 (6) |
| `10de:139b` | GM107, no tables | 1140:0002 | 0 / 0 / 0 | `0x56` / 0 |

(The ROM row count is the BOOST header's. Among the CSTEP headers seen are
`10 07 08 04 05 41`, `10 09 08 06 05 4f` and `10 09 08 06 05 51`; the 4 / 68
tables (`10de:1347`, `10de:1391`) carry other headers. Header size is 7 or 9,
index size 8, entry size 5 throughout.)

What is modelled: one ClockManager domain (class 2, kind 13) and no class-3
domains, `Perf+0x357 = 1`, zeroed allocations, the P-state-4.0 context absent.
Consequences: emitted BOOST rows have zero `+0xc/+0xd` and `_nv050986rm`'s
P-state loop never runs, so there is no executed `+0xe/+0xf` and no executed
selection range; rows whose low five bits stock's mapping sends to zero are
absent. Entry bytes the parser does not write read as 0 in all executed
vectors; that the stock allocator zero-fills is not established.

Private oracle comparison (local result, not contained in this submission; recorded by the external task report):

- every CSTEP entry of the six table images (440 entries) equals the stock
  28-byte record byte for byte;
- the index records equal the stock records as multisets of (key byte, first,
  end) with `low5 == 0x10` as the sentinel; stock's order is not reproduced;
- every stock BOOST row's (key byte, min kHz, max kHz) is a decoded row; rows
  stock did not emit are not asserted beyond that;
- BOOST subentries and strides are `[D]` only: the harness has no class-3
  domain, so no stock output depends on them.

Committed synthetic tests (tables built in the tests, independent of any
image; they check the decoder against the derivation above, not against stock's
executed output):

| Test | Property exercised |
|---|---|
| `cstep_accepts_every_header_and_stride_stock_accepts` | header sizes 6, 7, 8, 9, 12 with their tails; index size 4, 8, 13 (index records 0 and 1 asserted, so the stride is pinned); entry size 5, 8, 9; 255 entries |
| `cstep_entry_field_conversions_follow_the_parser` | step 0/1/x1000, flag bits (`&3` 1, 2, 0, 3) |
| `cstep_index_records_follow_the_normalisation_rules` | key byte (`15-n`, `0x10`, `0xff`), `low5 == 0x10` sentinel, first/end bytes, end wrap |
| `boost_accepts_every_shape_stock_accepts` | version 1.0 and 1.1, wider header/row/subentry strides, zero subentry size, zero rows |
| `boost_rows_follow_the_parser_rules_with_and_without_subentries` | key byte, `low5 == 0x10` predicate, kHz scaling, rows with 0 / 2 / 1 subentries |
| `cstep_rejections_...`, `boost_rejections_...` | the order of the stock checks (version, count, sizes, reads, entry size; BOOST row size, subentry size, zero count) and each case's stock status; the local refusals other than those built in the tests are not asserted |
| `absent_table_and_generation_gate` | absent pointer, non-Maxwell gate, Maxwell with both CSTEP and BOOST pointers |
| `selection_*` | the selection derivation (exit order, arithmetic, ranges) |

Covered **only** by the private comparison: that the decoder's output equals
what stock's parsers produce on real Maxwell tables (field offsets, scalings,
key mapping as executed). The committed tests would pass unchanged if the
derivation and the decoder shared an error that real tables expose. The
descending/stable index sort named in the owner's list is not implemented
(stock's reordering is a single swap, see above; the decoder returns index
records in table order) and so has no test.

Not executed: BOOST version `0x10`, CSTEP header sizes 6 and 8 and above 9,
sizes other than index 8 / entry 5 / row 6 / subentry 6, and every stock
rejection (`[D]` and synthetic-table tests only).

## Selection tests

`[D]` only. The tests check the arithmetic and the exit order of the
implementation against the derivation above with synthetic Perf state; they are
not an oracle. No stock-built range object exists. With the harness's one
modelled domain (kind 13) the executed `_nv051013rm` probes return `0x4a` for
kind 13 (domain found, P-state collection `Perf+0x380` and the per-state ranges
absent) and `0x52` for kinds 0 and 7 (kind 0 matches the sentinel record; kind
7 has no record) [E, from the rerun JSON]; the executed exit order is consistent
with the derivation but covers no arithmetic.

### Where each selection input comes from

`PerfSelectionState` is a parameterisation of reads the instructions make; it
claims nothing about how stock fills them.

| Input | Read at | Stock's source |
|---|---|---|
| `domains[i].kind`, count | `Perf+0x1bc0+0x168*i` dword 0, `Perf+0x1bb8` (`0x06a0017f`-`0x06a001b1`) | `_nv050980rm` from ClockManager domain objects, record 0 a sentinel (executed in the harness: count 2, [E]); real-board contents not established |
| `blocks[p].first/end` | `Perf+0x1bc8+0x168*d+0x20*(p+1)` +0/+1 (`0x069ff464`-`0x069ff46f`) | `_nv050986rm` running row counts (`0x069d3258`, `0x069d33a7`), [D] from the adjudication; never executed here |
| `blocks[p].lowest_khz` | block `+4` = `Perf+0x1bcc+...` (`0x06a001e7`) | adjudication only: first selected BOOST row's min kHz (`0x069d33b2`-`0x069d33be`); not re-read here: caller-supplied; stock's source not established by this work |
| `blocks[p].offset_khz` | block `+0x10` = `Perf+0x1bf8+0x20*p+0x168*d` (`0x06a001ee`) | caller-supplied; `_nv050986rm` clears this field before row rebuild (`0x069d324c`-`0x069d3255`); `_nv050366rm` later writes it from a 16-byte entry's `+0xc` (`0x069c3678`), whose producer is untraced |
| `pstate_limit` | `[[Perf+0x380]+0x190]` (`0x069ff3e6`-`0x069ff40f`, `0x069ff42d`-`0x069ff444`) | caller-supplied; the adjudication identifies `_nv050986rm` as the writer from the P-state collection (`0x069d33a7`-`0x069d33be`); never populated in the harness, whose probes stop at `0x4a` |
| `boost_rows[i]` `max_khz`, `entry_first`, `entry_end` | `*(Perf+0x1b80)` rows, `+8`, `+0xe`, `+0xf` (`0x069ff4a9`, `0x06a00231`-`0x06a00247`) | rows from `_nv000243rm` ([E] for key/min/max); the rebuild and `+0xe/+0xf` from `_nv051009rm` (`0x069d3311`-`0x069d352b`, `_nv050986rm`) are [D] from the adjudication, never executed |
| `voltage_blocked` | `[Volt+0x152] != 0`, `Volt = [GPU+0x20e0]` (`0x06b39468`, `0x06a001ce`) | caller-supplied; stock's source not established |

## Not covered

No hardware run, and no board observation is claimed or reproduced. Selection had limited executed early-exit probes, but no success, range choice or output. No register access, no caller
(suggestions only, not established consumers: the GM107 P0 boost work, NVML
clock reporting; each needs its own lifecycle review). The selector mapping
`_nv000177rm`, the reordering of index records and the Perf builders are not
implemented. Stock's source for `offset_khz`, `pstate_limit` and
`voltage_blocked` is not established (see the input table).

Not covered by the committed synthetic tests or private parser comparison: `header_tail` handling is synthetic-only; CSTEP index low bytes and record bytes `+6/+7` are not compared; BOOST bytes `+0xc..+0xf`, row order, subentries and strides are not compared. Stock statuses are not asserted by the private comparison, and the no-table image compares no table output. Selection early-exit probes and the index-sort emulation are local results without committed inputs or scripts.

Limit of the comparison: the generator, the decoder and the test helpers come
from one reading of the parsers. The executed stock output pins byte offsets,
scalings, the entry/step/flag rules, the index-record end/first bytes, the key
byte and the `low5 == 0x10` sentinel. It cannot catch a shared misreading of
anything not executed: the selector mapping (tests only require stock's rows
to be a subset of the decoded rows), BOOST subentries and strides (no class-3
domain in the harness), the order of stock's index records (compared as
multisets; the single-swap emulation above is local and not reproducible from the tree), and the whole selection.
