# R580 GSP status-element decode

This record documents the stock behavior behind the four `recv_rpc` cases changed in PR #1828. Evidence tags follow `CONTRIBUTING.md`: `[D]` is static stock-binary analysis; `[O]` is recorded observation; `[I]` is inference. No hardware observation is claimed here.

## Binary and call path

`[D]` The analyzed stock object is NVIDIA 580.178.04 `nv-kernel.o_binary`, SHA-256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`, as resolved by the configured `$NV_RS_580_BINARY` reference. The read-only Ghidra project identifies `_nv000342rm` at `0x619a010`, `_nv046458rm` at `0x619ab90`, `_nv046457rm` at `0x619ab00`, and `_nv046460rm` at `0x619ac10`. Targeted instruction inspection was used to establish branch order, unsigned comparisons, return values, and the caller's treatment of the consume result where decompiler output obscures them. No Ghidra names, types, comments, or project state were changed.

`[D]` `_nv000342rm` is the receive/parse routine. It reads status pages through `_nv046458rm`, and consumes them through `_nv046460rm`; the latter may refresh producer availability through `_nv046457rm`. In the normal nonsecure path, the receiver stages pages, checks the checksum, checks sequence, then applies the RPC length bound. The secure/crypto route is separate; the rules below do not claim coverage of that route.

## Four decode rules

### 1. A later status page is missing

`[D]` `_nv000342rm` at `0x619a058` requests each page from `_nv046458rm`. A missing first page returns warning `0x10006` immediately. A missing later page selects status `0x55` and retries the page acquisition, with the retry counter initialized to three at `0x619a032`; exhaustion falls through to the common consume attempt. The final `_nv046460rm` call at `0x619a140` uses the declared element page count. If that final availability check fails, the receiver returns `0xffff` and does not advance `rxSeqNum`. If it succeeds, the pages are consumed and the receiver increments `rxSeqNum` once before returning the selected decode status. `_nv046458rm` checks cached producer availability first and refreshes through `_nv046457rm` when the requested page index is not cached; this allows a delayed page to arrive during retry.

The queue is therefore not consumed when the final page check remains short; a late page can make the subsequent retry/consume succeed. The retry status itself is not exposed when consume fails: the result becomes `0xffff`.

**Test pin:** `legacy_ring_element_count_past_queued_pages` (`src/nvidia/src/gpu/fake_gsp/tests.rs:236`) checks delayed publication and still-missing pages through `recv_rpc`; it cannot establish the stock implementation or the hardware producer timing.

### 2. `elemCount` is zero

`[D]` `_nv000342rm` reads `elemCount` from the first status page at `0x619a08c`. Its page loop enters once before testing whether more pages are needed, so a zero count still causes the first page to be staged and decoded. The common consume path calls `_nv046460rm(queue, 0)`. The helper accepts zero pages, republishes the unchanged read pointer, and subtracts zero from cached availability. On a successful consume, `_nv000342rm` increments `rxSeqNum` once. The receiver does not treat zero as “no element.”

**Test pin:** `legacy_ring_element_count_zero_is_never_consumed` (`src/nvidia/src/gpu/fake_gsp/tests.rs:296`) asserts acceptance and sequence advance for a zero-count element; it cannot prove the stock loop or queue-register side effects.

### 3. RPC version and signature fields

`[D]` In the normal nonsecure `_nv000342rm` path, the integrity check covers the staged status element but there is no independent comparison of the RPC version or signature fields before success. The fields are bytes within the checksum-covered region; matching a valid checksum is still required. This finding is limited to this receive path and does not imply other RPC entry points ignore those fields.

**Test pin:** `legacy_ring_recv_ignores_rpc_version_and_signature` (`src/nvidia/src/gpu/fake_gsp/tests.rs:327`) changes those fields and reseals the checksum before calling `recv_rpc`; it cannot prove that stock never validates them on another path or in secure mode.

### 4. RPC length is out of range

`[D]` In `_nv000342rm`, checksum validation and receive-sequence comparison precede the length check. The length at the staged RPC header offset `+0x38` is reduced by `0x20` using 32-bit arithmetic and compared unsigned with `0xffb0` at `0x619a127`-`0x619a132`. A value greater than that bound selects status `0x3a`. This check occurs before the common `_nv046460rm` consume. If consuming the declared pages succeeds, `rxSeqNum` advances once and status `0x3a` is returned; if consumption fails, `0xffff` wins and `rxSeqNum` does not advance. The checksum loop's end is formed from the 32-bit `length + 0x30` result and advances in qword units; wraparound is therefore part of the stock calculation, not a reason to omit checksum checking.

**Test pin:** `legacy_ring_rpc_length_out_of_range` (`src/nvidia/src/gpu/fake_gsp/tests.rs:354`) verifies error ordering and the returned status for its crafted valid-checksum message; it cannot show every 32-bit boundary/wraparound input or hardware consumption failures.

## Consume failures

`[D]` `_nv000342rm` calls `_nv046460rm` in two places. On the older-element skip (`0x619a283`), a negative result is only logged (`0x619a33d`) and the loop continues with the extra read already granted (`0x619a289`). On the common exit (`0x619a138`-`0x619a140`), a negative result returns `0xffff` (`0x619a320`) and `rxSeqNum` is not advanced. Neither path returns the callee's own status.

`recv_rpc` follows this for its own register accesses: a failed consumer-index write or producer-index read inside `mark_consumed` is treated as that consume failing, not returned as the register status.

**Test pin:** `legacy_ring_consume_failure_is_generic_and_keeps_the_sequence` (`src/nvidia/src/gpu/fake_gsp/tests.rs:196`) fails the consumer-index write in the model and asserts `0xffff`, the unchanged sequence and the read count for both places. It cannot show which stock callback failures occur on hardware.

## Reachability and limits

`[D]` The changed receiver is selected by `src/nvidia/kernel/gsp_bringup.rs` only for `GspAbiVersion::R580`; R620 uses `recv_rpc_620`. The module parameter `gsp_abi` defaults to 620 (`kernel-open/nvidia/rmapi_node.c:1208-1209`). On the GSP-RM families that have a boot mode (Turing and later), default `ga10x_gsp=1` selects `ga10x::open` rather than the unified `gsp_bringup` route (`kernel-open/nvidia/ga10x_adapter.c:37-39`; `src/nvidia/kernel/gsp_bringup.rs:4592-4593`). Consequently these changes alter no behavior with default parameters on any chip. They are for the explicitly selected unified bring-up configuration `ga10x_gsp=0 gsp_abi=580` on a GSP-RM family.

`[D]` A repository search of `tools/`, `tests/`, and `docs/` finds no exact combined configuration used by an automated test or run recipe. Those areas mention each parameter independently, the GA10x unified path with ABI 620, and the R580 ABI under the default GA10x path. The saved TU117 tester report attempted `ga10x_gsp=0 gsp_abi=580` but stopped before GSP boot because firmware was missing; it did not exercise the receiver. Open upstream PR search likewise found no work that exercises the combined configuration. PR #113 mentions `ga10x_gsp=0` but its body does not specify `gsp_abi=580`; the other open GSP work does not claim this combined path.

`[O]` The saved TU117 and AD107 tester observations report that their default runs did not reach `recv_rpc`. They are no-regression observations only, not validation of these decode rules.

The four focused host tests establish behavior in the fake legacy queue through the production `recv_rpc` entry point, but do not establish live firmware timing, queue MMIO publication, chip-specific reachability, secure-path behavior, or hardware parity. Out-of-staging/scratch data remains outside this change's modeled behavior.

## Consumer boundary added after review

`[D]` The transport result remains unchanged: a passing checksum and matching `seqNum` with an in-range
declared length can still return successfully, consume `elemCount` pages, advance `rx_seq`, and report the
declared payload length even when that length extends past the current element's pages. Checksum bytes beyond
those pages still come from the reused staging buffer. This is stock's receive behavior described above.

`[D]` `ReceivedRpc` now carries both the declared payload length and a payload slice limited to
`min(declared_payload_len, max(elemCount, 1) * MSG_PAGE_BYTES - 0x50)`. Production consumers use that slice.
The core `recv_rpc_reassembled` helper and the runtime `GspRpcEngine` feed only that slice to
`ContinuationAssembler`; absent bytes therefore remain outstanding and the reply times out unless real
continuation elements supply them. The boot wait and runtime wait pass only the bounded slice to sequencer
dispatch; if `cmd_index` spans past it, `execute_rpc_sequencer` returns its existing `0x25` length failure
before executing commands outside the view. `GSP_POST_NOCAT_RECORD` decoding also sees only the bounded
slice. `GSP_INIT_DONE` continues to use only the RPC header.

These reply and sequencer outcomes are our consumer rules, not stock parity claims. Stock passes the staged
buffer to its consumers without an element-page bound and proceeds using bytes left beyond the current
element. The bounded view does not alter the transport's status, consume, or counter results. The 620 receive
and the separate GA10x path retain their existing behavior. Host consumer tests cover the fake status queue
and production entry points; they do not establish what firmware sends or exercise hardware.

`ContinuationAssembler::push` derives the declared span from each R580 reply's RPC header. If an element
stages fewer bytes than its header declares, the assembler keeps the staged
prefix at its producer offset, marks the reply incomplete, and does not let later continuation bytes fill
the gap. The receive path still consumes the element exactly as `recv_rpc` did; this is a defensive
consumer rule. Such a reply waits for the bounded receive loop to time out (`0x65`) and cannot be copied
out as a successful, shifted layout. A complete, contiguous stream can still finish on its final permitted
receive in `recv_rpc_reassembled`.
