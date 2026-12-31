# Offline testing

Host-only tests that need no GPU and no loaded module. They run as part of `cargo test --workspace`.

## Fake GSP (page-ring transport)

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fake_gsp
```

Code: `src/nvidia/src/gpu/fake_gsp.rs` (model) and `fake_gsp/tests.rs` (tests), `#[cfg(test)]` only.

### What is modelled

- `LegacyGsp` plays GSP-RM's side of the page-ring transport in `gpu::gsp_transport`
  (`send_rpc`, `recv_rpc`, `send_rpc_fragmented`, `recv_rpc_reassembled`,
  `wait_for_rm_init_done`): the `NV_PGSP_QUEUE_HEAD` / `CMDQ_TAIL` / `QUEUE_TAIL` / `MSGQ_TAIL`
  registers of queue 0, a small wrapping ring, multi-page elements. It decodes every element
  the driver publishes (XOR checksum, element count, sequence) and records violations, and it
  writes replies, including ones split into `CONTINUATION_RECORD`s, into the status ring.
- Faults: a reply with a bad checksum (persistent, or gone on the next read), a status element
  whose `seqNum` is ahead of or behind the driver's receive counter, a status element whose
  `elemCount` is 0 or past the pages queued (pages published late, during or after the reads, or
  never), an RPC header with another version or signature, an `rpc.length` out of range or past the
  element, a full command ring (with or
  without GSP freeing it during the wait), a continuation record with a skipped RPC sequence, a
  reply cut short after its primary packet, a `GSP_INIT_DONE` that never comes or carries an
  `rpc_result`. The model keeps a clock that only the driver's `delay_us` advances.

### What the tests pin

The tests assert stock 580.178.04 CPU-RM's statuses and queue state for the same wire input. They
were derived from the closed binary (`nv-kernel.o_binary`: `_nv000342rm` `GspMsgQueueReceiveStatus`,
`_nv000343rm` `GspMsgQueueSendCommand`, `_nv013989rm` `_kgspRpcSendMessage`, `_nv013893rm`
`_issueRpcLarge`, `_nv013982rm` `_kgspRpcDrainOneEvent`) and the open-gpu-kernel-modules 580.178.04
sources: `message_queue_cpu.c` and `kernel_gsp.c` in `src/nvidia/src/kernel/gpu/gsp/`, `rpc.c` in
`src/nvidia/src/kernel/vgpu/`, `nvstatuscodes.h` in `src/common/sdk/nvidia/inc/`.

- A status element with one payload byte flipped (headers still valid) fails the XOR checksum.
  `recv_rpc` reads it three times (`nMaxRetries = 3`, `message_queue_cpu.c:615`), returns
  `NV_ERR_INVALID_DATA` (`0x25`, `:685-688`), marks it consumed and advances its receive counter
  (`:772-782`). A corruption the second read no longer sees is received normally.
- Every status element's `seqNum` must equal the driver's receive counter (`RingIndices::rx_seq`,
  `message_queue_cpu.c:693-717`). Any other element fails like a bad checksum (three reads,
  `0x25`, consumed, counter advanced), except that an older element which brings the reads closer
  to the counter is skipped and earns one more read; when only such elements were queued the
  receive ends with an empty queue.
- A status element whose `elemCount` (+0x28) is past the pages queued: each read stops at the first
  missing page with `NV_ERR_NOT_READY` (`0x55`, `message_queue_cpu.c:636-645`); after the three reads
  stock looks at the producer index once more before marking the element consumed. Still missing:
  nothing is consumed, the receive counter stays, and the receive fails with `NV_ERR_GENERIC`
  (`0xffff`, `:772-778`), the same again on the next receive. Arrived: the pages are consumed
  unchecked, the counter advances, and the receive fails with `0x55`. Pages that arrive during the
  reads are read normally.
- A status element whose `elemCount` is 0: only its first page is read and checked; a good element is
  returned but zero pages are marked consumed while the counter advances (`:772-782`), so it stays at
  the head of the queue and every later receive reads it as an older element: skipped once without
  moving, four reads, `0x25`, counter advanced.
- The RPC header's version and signature are not checked on receive (stock's status queue and
  `_kgspRpcDrainOneEvent`, `kernel_gsp.c:1808-1820`, never read them).
- `rpc.length` outside `0x20..=0xffd0`: the checksum covers `0x30 + rpc.length` bytes taken modulo
  2^32, rounded up to whole 8-byte words, then the sequence is checked, and only then the length:
  `NV_ERR_INVALID_PARAM_STRUCT` (`0x3a`, `:761-770`) when checksum and sequence pass and the final
  consume succeeds. A failed checksum still gets three reads and `0x25`; a failed final consume
  returns `0xffff` without advancing the counter. The checksum is taken from the staging area
  (`scratch`, stock's `pCmdQueueElement`), so an in-range length past the element's pages includes
  whatever bytes were already there. `recv_rpc` preserves that transport result and declared length,
  but its `ReceivedRpc.payload` view ends at the bytes staged from the current element. Reply assembly,
  boot and runtime event dispatch use that bounded view. An incomplete reply waits for continuation
  data and times out if none arrives; in the runtime engine, a following message that is not the
  matching continuation or a handled event is refused with our existing `0x25` rule. A sequencer
  stream whose declared command span reaches beyond the view fails its existing length check (`0x25`).
  These are our consumer rules; stock proceeds with the staged bytes.
  Reply assembly also compares each staged slice with that fragment's declared payload span. A short
  staged fragment leaves a permanent gap: later continuation bytes cannot move into its missing suffix,
  and the bounded wait ends with `NV_ERR_TIMEOUT` (`0x65`). The transport still consumes and accounts for
  the element according to stock. In `recv_rpc_reassembled`, a contiguous reply that completes on receive
  64 is returned as success; an incomplete stream after 64 consumed receives still times out. The runtime
  engine's message bound is `max(1, max_poll_iters) + 64` consumed messages.
- A consumer-index write that fails (`LegacyGsp::fail_msgq_tail_write`): the receive does not return
  the register status. On the final consume it fails with `NV_ERR_GENERIC` (`0xffff`) and the counter
  stays; on the skip of an older element the failure is ignored, the extra read is still granted, and
  the receive ends at the final consume (`_nv000342rm`, `reports/gsp-status-decode-rea/README.md`).
- A full command ring: `send_rpc` waits up to 1 s for each element's space
  (`message_queue_cpu.c:522-547`), then returns `NV_ERR_BUSY_RETRY` (`0x03`, `:549-556`) without
  publishing; `send_rpc_fragmented` turns that into `NV_ERR_GENERIC` (`0xffff`, `rpc.c:2081`,
  `:2118`). The RPC header's sequence (`RingIndices::next_seq`, stock `pRpc->sequence`) was taken
  before the queue was tried (`kernel_gsp.c:405`) and stays advanced; the element counter
  (`RingIndices::tx_seq`, stock `txSeqNum`) advances only on success (`:588`). If GSP frees the ring
  during the wait, the send goes through.
- A large request goes out as a primary packet plus `CONTINUATION_RECORD`s; a split reply is
  reassembled; a continuation record whose RPC header sequence is skipped (the element's own
  `seq_num` stays in order) is dropped as an unexpected message, like every later record that no
  longer matches, and the wait ends in `NV_ERR_TIMEOUT` (`0x65`; `kernel_gsp.c:1814-1820`,
  `:1648-1658`); a reply cut short times out (`0x65`).
- `wait_for_rm_init_done` times out without `GSP_INIT_DONE` and returns the `rpc_result` that
  `GSP_INIT_DONE` carries. Same as stock `kgspWaitForRmInitDone_IMPL` (`kernel_gsp.c:5266-5273`).

### What is NOT modelled

- Real GSP-RM behaviour. Statuses, reply sizes and ordering are chosen by the test; they only
  exist on hardware. A passing test means the driver handles that wire behaviour, not that
  GSP-RM produces it.
- Timing. Stock's 1 s command-queue timeout is wall-clock time (`gpuSetTimeout`); master counts the
  time it spends in `delay_us` (10 µs steps) and not the register reads between them, and the model
  advances its clock only on `delay_us`. Stock's retry log throttling (`txBufferFull`) is not
  reproduced.
- Status elements whose stock outcome depends on bytes master does not hold. `recv_rpc` refuses them
  with its own `0x2f` and leaves them queued: a whole element with a page past `scratch` (the kernel's
  is 2 pages; stock stages up to 16 and writes past its staging area beyond that), and a checksum
  that would cover bytes past `scratch` or past stock's 64 KiB staging area (stock sums what is
  there, or memory after it). The confidential-compute variant of the receive (checksum over every
  page, then decryption) is not modelled.
- The `SysmemGspQueue` receive in `gsp_msgq.rs` keeps its own rules (`0x2f` for a bad element).
- The kernel's `GspRpcEngine` (`gsp_bringup`) reassembles replies with its own loop: it skips late
  replies of timed-out requests but still refuses any other message that does not match the
  awaited function and sequence with `0x25`, where stock drops it and keeps waiting. Its tests run
  the 620 path (`DEFAULT_GSP_ABI`), so the R580 consumer-boundary tests exercise it explicitly.
- The 620 MCTP+NVDM element on the same rings (`send_rpc_620`, `recv_rpc_620`,
  `send_rpc_fragmented_620`), which `gsp_bringup` uses when `gsp_abi` is 620. The element has
  no checksum (`unpack_message_620`) and no `seqNum`; a full command ring still refuses the RPC
  at once with master's `0x1a`, which was not checked against a 620 binary.
- The kernel crate: `gsp_bringup::GspRpcEngine`, DMA allocation and coherency, session
  teardown, interrupts, timing, the CPU sequencer and boot (`execute_gsp_boot`), and the GA10x
  runtime's own queues (`ga10x*.rs`). Their GMCAPI-generation queue library and GMCAPI/NVKV exchange are
  checked separately, in two steps:
  - *Generated reference vectors.* The oracle tools (`tools/oracle_gmc_*.py`, `tools/gmc_facts.py`) compile
    NVIDIA's sources of a release (`msgq.c`, the GMCAPI dispatch, the NVKV and static-info code, the HS-binary
    loader) and record their behaviour as `src/nvidia/src/profile/v<release>/vectors/*.rs`.
    `tools/driver_profile.py add` generates them for each profile's release (`docs/DRIVER_PROFILES.md`). They
    are data only: generating them for a release tests nothing by itself.
  - *Rust test coverage* (`cargo test -p nv-rs-core gmc`, `cargo test -p nv-rs-core nvkv`):
    - every profile (615.71.09, 620.85.02, 621.73.03, through `profile::with_profiles!`): the GMCAPI event and
      drain steps of `vectors/gmcapi.rs` (`gmcapi_events_and_drains_match_every_profile`) and the system-info
      calls of `vectors/sysinfo.rs` (the `gsp_gmc` tests), each replayed under its own profile;
    - **615.71.09** only (`profile/v615_71_09/vectors/`, included by path): the GMCAPI request steps
      (`gmcapi_matches_reference_trace`; 620.85.02 changed `gpuSendGmcRpc_KERNEL`, not ported yet) and the
      `msgq_gmc` and `nvkv` vectors.

## Fuzz / property tests

`src/nvidia/src/rmapi/fuzz_tests.rs` (seeded xorshift, no extra dependencies):

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fuzz_
NV_RS_FUZZ_ITERS=30 cargo test -p nv-rs-core --lib fuzz_   # random payloads per case (default 2); scales the codec rounds too
```

- **Control sweep**: every exported method of `control_table::METHODS` (plus unknown, null and
  deprecated-converter commands) goes through `ControlNode::prepare` + `execute` as
  `NV_ESC_RM_CONTROL`, on a client, device, subdevice and BinaryApi object of a modelled GV100.
  Sizes: declared, 0, declared±1, `MAX_PARAMS+1`; payloads zero / 0xff / random; random flags.
  Asserts: no panic, status defined (`< 0x80`, a `NV_WARN_*` in `0x1xxxx`, or `0xffff`),
  copy plan `<= MAX_PARAMS`, and an identical transcript hash for the same seed.
- Other tests: `execute` with a block of the wrong length is refused (no panic, a defined
  status other than OK), repeated calls do not regain OK after a refusal, oversized plans are
  capped.
- **Codec properties**: PTE encode/decode round trip and canonical decode (all architectures
  and page sizes), PDE/leaf-plan never panic, GSP message pack/unpack round trip plus
  single-bit corruption detection, RM control/alloc header round trips, and random-byte
  decoders that must not panic (CrashCat packets, the GA10x `GspStaticConfigInfo` parser
  `ga10x_gsp::parse_static_info`, the GMCAPI NVKV walker `nvkv::decode` and
  `gsp_gmc::decode_static_info`).
