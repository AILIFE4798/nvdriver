# Turing (TU102) clock/memory offsets and V/F control under GSP-RM — research note and test plan

Status: research note first written on `master` `c25c91a1` (2026-12-17) and refreshed on `master`
`61385153` (2026-12-20), including the approved live VF-offset probe result below. No raw register writes
were performed. `[A]` = static analysis of this tree / upstream docs, `[O]` = observed on the Quadro RTX
6000 (`10de:1e30`, TU102, VBIOS `90.02.4A.00.02`) in a VFIO guest, `[T]` = stock driver observed on the
same card. The approved live probe found that the GSP-RM domains are exposed but their VBIOS/GFW delta
bounds are `[0, 0]` kHz, so the existing clamped offset parameters are no-ops on this card; nothing here
authorizes raw BAR0/register writes, VBIOS edits, or fan/voltage experiments.

## Summary

- nvdriver has GSP-RM clock controls: `gpc_clk_offset_mhz`, `mem_clk_offset_mhz`, per-PCI-BDF override
  maps and the `gpc_clk_max_mhz` ceiling, all runtime-writable through sysfs (0644) on current master, and
  they are **not chip-gated**: on the default `ga10x_gsp=1` path (which TU102 uses) they run the same
  GSP-RM control sequence used on Ada. The approved live probe below (run on an earlier tree where the
  offsets were load-time 0444 parameters) observed both domains on TU102 (GPCCLK index 0, MCLK index 1)
  with VBIOS/GFW delta bounds `[0, 0]` kHz, so the clamped offset path is a no-op on this card.
- The `disable_cuda_p2=1` opt-in (#1059) is a separate, already-proven TU102 gain: stock and nvdriver
  default hold P2 / 6500 MHz under CUDA; `disable_cuda_p2=1` keeps P0 / 7000 MHz and raises `cudaload`
  read from 610.6 to 658.7 GB/s (+7.9 %) and copy from 511.2 to 545.1 GB/s (+6.6 %) on this card `[O]`.
- The GV100 V/F / HBM NDIV work (`v100_hbm_ndiv`, `v100_p0_gpc_ndiv`, NAFLL and PMU V/F code) is pre-GSP
  Volta raw-register/PLL machinery and does **not** transfer to Turing GSP-RM, where clocks, V/F and power
  control live in GSP-RM firmware. On Turing the host-side GSP-RM surface is the clock-domain offset and
  ceiling controls plus ordinary routed device controls.
- Under the 220 W board cap the card is power-bound on fp32 GEMM (214–223 W observed), so core V/F offsets
  are expected to have little or no effect on compute-bound work; memory offsets act on a much smaller
  power share but would require positive MCLK headroom to improve decode/bandwidth-bound work, which this
  card's `[0, 0]` MCLK bounds do not provide.

## What is already implemented for GSP-RM

### Module parameters `[A]`

Current master exposes the GSP-RM clock controls as runtime-writable (`0644`) sysfs parameters in
`kernel-open/nvidia/gpu_owner.c` (defaults 0):
- `gpc_clk_offset_mhz` / `mem_clk_offset_mhz` (`gpu_owner.c`): GPCCLK VF offset in MHz and the
  NVML-effective memory VF offset (`1000 = +500 MHz` real GDDR6), clamped to VBIOS bounds;
- `gpc_clk_offset_map` / `mem_clk_offset_map` / `gpc_clk_max_map`: optional per-PCI-BDF overrides;
- `gpc_clk_max_mhz` (`gpu_owner.c`): GPCCLK frequency ceiling in MHz (`0` = unlocked, `210..5000`
  MHz) via `0x2080_e0af`.

The accessors are `nv_rs_gpc_clk_offset_mhz` / `nv_rs_mem_clk_offset_mhz` / `nv_rs_gpc_clk_max_mhz`
(`gpu_owner.h`, `gpu_owner.c`) plus the atomic snapshot
`nv_rs_gsp_clk_override_snapshot` (`gpu_owner.c`) consumed by
`read_clock_override_targets` (`src/nvidia/kernel/ga10x.rs`). Sysfs writes bump a generation
counter and queue a delayed sync work item (`gpu_owner.c`). The approved live probe
below ran on an earlier tree where the two offset parameters were load-time `0444` module parameters, so
it loaded one module build per arm.

`disable_cuda_p2` is in `gpu_owner.c` (bool, default 0): it intercepts
`NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL` (`0x0080_1909`) in `gsp_route::pre`
(`src/nvidia/kernel/gsp_route.rs`) and returns NV_OK without forwarding to GSP-RM; the native
fallback reconcile path is `gsp_route.rs`. There is no chip gate.

### Where the offsets are applied `[A]`

`Ga10xGpu::apply_clock_offsets_locked()` (`src/nvidia/kernel/ga10x.rs`) is called from
`sync_clock_overrides_locked()` (`ga10x.rs`), which runs at boot from `publish_facts()`
(`ga10x.rs`) and again on live sysfs generation changes (the queued work in `gpu_owner.c`), on
the `ga10x*.rs` path that TU102 uses with default `ga10x_gsp=1`
(`kernel-open/nvidia/ga10x_adapter.c`). There is **no chip-family or GSP-release gate**; the
conditions are:
- no pending domain sync for either offset → skip before any RPC (`ga10x.rs`), so the default
  path sends nothing (per-domain applied/uncertain state lives in `ClkDomainTracker`,
  `src/nvidia/src/gpu/gsp_clk_offset.rs`);
- the three control IDs must have the expected parameter size in the active ABI's table
  (`ctrl_size_matches`, `ga10x.rs`): on the 580 path `0x2080_9029` (904 bytes),
  `0x2080_9030` (1544) and `0x2080_d031` (1544) are all present at those sizes; in GMCAPI/615 mode an
  absent table entry is tolerated;
- a live client/subdevice (`ga10x.rs`).

The sequence is pure GSP-RM RPCs (no BAR0 writes):
1. `0x2080_9029` GET_INFO (`904 B`) → `parse_prog_domains` (`gsp_clk_offset.rs`) takes
   `progMask = reply.progMask & objMask` (`+0x00`/`+0x04`) and parses only selected domain descriptors
   (`+0x08 + i*28`), recording per-domain VBIOS `[min_khz, max_khz]` (`+0x10` maximum, `+0x14` minimum)
   for GPCCLK (`0x1`) and MCLK (`0x10`);
2. `0x2080_9030` GET_CONTROL (`1544 B`) → `prepare_get_control` (`gsp_clk_offset.rs`) writes
   `progMask` at `+0x04` in the zeroed request; `patch_control_offsets_with_reset`
   (`gsp_clk_offset.rs`, wrapper `patch_control_offsets`) patches the `delta_khz`
   field at `+0x08` of the 48-byte domain records for domains selected by `GET_CONTROL`'s masked
   `progMask`, clamped by `DomainRange::clamp_khz` (`gsp_clk_offset.rs`; GPC is MHz × 1000 kHz,
   MCLK is offset × 500 kHz per the NVML effective-offset semantics);
3. `0x2080_d031` SET_CONTROL (`ga10x.rs`), only when `patched_mask != 0`.

The failure and partial-domain paths differ and are logged separately:
- If the `0x2080_9029` RPC itself fails (non-zero status or no copyback), or its reply does not parse
  (`domains` is `None`), the block is skipped: no bounds log is emitted, no GET_CONTROL/SET_CONTROL is
  sent, and `completed` stays `false` so `sync_clock_overrides_locked` reports failure and schedules a
  bounded delayed retry (`ga10x.rs`; retry work in `gpu_owner.c`). If this was the first sync,
  `clk_overrides_initialized` stays unset. After an earlier successful sync it stays set, so the retry that
  succeeds does not log the VBIOS bounds again.
- If `0x2080_9029` succeeds, `ga10x.rs` records the discovered domain slots and, on the first
  successful sync (`!clk_overrides_initialized`), logs `GSP clock VBIOS bounds gpc (min_khz, max_khz,
  index)` or `... mclk ...` for each domain present with valid bounds (`min_khz <= max_khz`). A missing
  domain or an empty `progMask` leaves only that domain unpatched while a present domain can still be
  patched (`gsp_clk_offset.rs`).
- `0x2080_9030` GET_CONTROL then runs; `patch_control_offsets` patches only domains that are present,
  programmable (bit set in `GET_CONTROL`'s masked `progMask`) and have a non-zero clamped value, or an
  explicit clear-to-zero when sysfs owns a settled offset (`force_*_zero` in
  `patch_control_offsets_with_reset`). `patched_mask == 0` completes without `0x2080_d031` SET_CONTROL
  and emits no offsets log (if an owned clear-to-zero could not be satisfied, `completed` stays `false`
  and the sync retries); a non-zero mask sends SET_CONTROL, updates the tracker, and logs `GSP clock
  offsets (gpc_khz, mclk_khz, mask, status)` (`ga10x.rs`). A missing offsets log alone does
  not prove domain absence and does not distinguish a zero clamp from an RPC or GET_CONTROL failure:
  diagnose each domain from its bounds log and the GET_INFO/GET_CONTROL status.
- `gpc_clk_max_mhz` is separate: `apply_gpc_clk_max_locked` (`ga10x.rs`) sends `0x2080_e0af`
  (`PERF_LIMITS_SET_STATUS_V2`) and, when clearing to `0`, tracks the companion `0x2080_206f`
  locked-clock reset, logging `GSP clock ceiling (max_mhz, freq_khz, status, reset_status)`.

### Other GSP-RM clock/perf controls in this tree `[A]`

- NVML `nvmlDeviceSetGpcClkVfOffset` / `SetMemClkVfOffset` route as ordinary device controls to GSP-RM; the
  615-mode report notes they "work on master as they are" (`docs/FIELD-REPORT-rtx-4050-laptop-ad107-615.md:44-47`).
  No `RmEnableDynamicPstate` or `0x2080_029c` implementation exists in the tree (grep finds none).
- `unlock_ada_tensor` / `unlock_tensor_fp32_acc` (`gpu_owner.c`) is the Turing/Ampere/Ada SM
  speed-select FP32-accumulate Tensor Core unlock, run on the GSP paths (`ga10x_gsp.rs`, with
  a read-only `pre-GSP tensor speed-select probe` log). A Quadro workstation die is expected to report
  `AlreadyUnlocked` or `PlmLocked`; it is not a clock/V-F control.
- No partition/dynamic-pstate registry keys are wired beyond the clock-domain offset and ceiling controls
  above.

## GV100 V/F framework and applicability to Turing `[A]`

- `v100_hbm_ndiv` (runtime 0644, with a per-BDF map), `v100_p0_gpc_ndiv` (default 511 = VBIOS VPSTATE
  auto, hard cap 172 = 1290 MHz) and `v100_pmu_power` (`kernel-open/nvidia/gpu_owner.c`) feed the pre-GSP
  GV100 bring-up path (`src/nvidia/kernel/pmu_bringup.rs`, calling `hbm_clock`).
- `src/nvidia/src/gpu/hbm_clock.rs` implements the GV100 HBM2 NDIV unlock via a write-only multicast
  PLL write (`0x98BC98`) with `PMC_BOOT_0` canary, 16-FBPA lock polling, readback and rollback
  (78/80/82 = 1053/1080/1107 MHz). NAFLL `SW_OVERRIDE_NDIV`, PMU VOLT V/F scaling and the 5 Hz power-cap
  governor are GV100-only (`docs/v100-notes.md`, `docs/PARITY_AND_UNLOCKS.md`).
- None of this runs on TU102: Turing clocks/V/F are owned inside GSP-RM, and the host has no NDIV/PLL
  equivalent. The only upstream-compatible Turing surface is the GSP-RM clock-domain offset framework above
  (plus routed NVML controls).

## What TU102 measurements already show `[O]` `[T]`

On the Quadro RTX 6000 in a VFIO guest, matched 580.178.04 userspace and GSP-RM `580.178.04` (held 6.12.122
kernel, 220 W cap, fan 98–100 %; see the TU102 field report, PR #1861 and follow-ups):
- stock 580 default: `cudaload` read **610.5 GB/s**, copy **511.5 GB/s**, fp32 **15927.6 GFLOPS**,
  P2 / 6500 MHz; stock 620 default: 610.7 / 511.4 / 16058, P2 / 6500.
- nvdriver default (`disable_cuda_p2=0`): 610.6 / 511.2 / 15996.1, P2 / 6500 in-kernel.
- nvdriver `disable_cuda_p2=1`: steady **P0 / 7000 MHz**, read **658.7 GB/s** (+7.9 %), copy
  **545.1 GB/s** (+6.6 %), fp32 15857.2 at the 220 W cap (66–72 °C), no Xid. Stock 620 with application
  profile key `0x166c5e=0` gave 659.1 / 545.5.
- The CUDA matrix additionally showed the CUDA limit control dominates the stock default P2 behaviour; the
  approved live probe below found no effect from the offset parameters on this TU102 card, whose VBIOS
  bounds are `[0, 0]` kHz.

Why power cap matters: fp32 GEMM already draws 214–223 W at P0, so the board is power-bound and GSP-RM
backs clocks off to stay inside the cap; a GPC V/F offset moves the target curve but is expected to yield
≈0 on compute-bound work. GDDR6 clock power is a small share of 220 W and read/copy are bandwidth-bound,
so a memory offset could improve throughput only if the card permits a positive MCLK delta; this card's
`[0, 0]` MCLK bounds do not.

## Test plan for the VFIO guest (historical plan; live probe approved and executed)

Rules: fan 100 % via `nvmlDeviceSetFanSpeed_v2` and readback (98–100 %), `nvidia-smi -pm 1` + `-pl 220`
verified (`Current Power Limit 220.00 W`), abort and cool at **≥ 90 °C** or at (GPU slowdown temperature − 2 °C) if lower, or on any thermal/HW
slowdown event; readings of 83–89 °C count as normal only while below the GPU's applicable abort threshold,
so a GPU with an 87 °C slowdown temperature aborts at 85 °C (current rule); the approved probe below ran under the earlier,
more conservative ≥ 82 °C envelope that applied before this rule was raised. Stop on any Xid/oops/RC and
restore stock 580.178.04 modules. No VBIOS/sysfs reset, no raw BAR0/register writes. On the tree used for
the probe the offsets were 0444 module parameters, so each arm was an `rmmod`/`insmod nvidia_rs` with
`pci_target=0000:01:00.0 runtime_engines=1 uvm_sysfs_compat=1 driver_version=580.178.04` plus the arm
parameters (current master exposes the two offset parameters runtime-writable at 0644, so offset-only
changes need no reload; `disable_cuda_p2` is still a load-time 0444 parameter, so moving between the
default baseline and arm 1 needs a module reload); stock userspace/libcuda 580.178.04 stays. Per arm: verify `nvidia-smi -q` has 0
`Invalid Argument`, run `cudaload read/copy/fp32` (4–6 s each, fan 100 %, cap verified) and record
P-state, memory/gfx/SM clocks, power, temperature, throttle reasons, and dmesg error scan.

The first live step was **Probe 1 — does TU102 expose the clock domains at all?** (arm 2 below; executed by
the approved probe): dmesg was expected to show `GSP clock VBIOS bounds gpc ...` and `... mclk ...`
and `GSP clock offsets (gpc_khz, mclk_khz, mask, status)` with status 0 and the mask bits set (current
master logs these in `ga10x.rs`). The probe observed both bounds logs with
`[0, 0]` kHz bounds and no offsets log, so no SET_CONTROL was sent; whether GET_CONTROL succeeded and the
offsets were clamped to zero was not recorded. A missing offsets log alone does
not prove domain absence (zero bounds clamp to the same outcome, and a failed RPC or GET_CONTROL also emits
no offsets log): diagnose each domain from its bounds log and distinguish an RPC failure from a zero clamp.
With both domains present and zero-bounded, the remaining offset arms cannot apply an offset on this card and
no further negative experiments are needed.

| Arm | Parameters (in addition to defaults above) | Expected | Risk / note |
|---|---|---|---|
| 0 | none (baseline, already have) | 610.6 / 511.2 / 15996 | none |
| 1 | `disable_cuda_p2=1` | P0/7000, 658.7 / 545.1 (re-verify) | low; proven |
| 2 | `disable_cuda_p2=1 mem_clk_offset_mhz=500` | probe saw `[0, 0]` MCLK bounds, so no offset applied and no bandwidth change | low–med; probe 1 |
| 3 | `disable_cuda_p2=1 mem_clk_offset_mhz=1000` | further bandwidth only with nonzero MCLK headroom (none on this card) | med |
| 4 | `disable_cuda_p2=1 gpc_clk_offset_mhz=100` | fp32 ≈0 at 220 W; probe saw `[0, 0]` GPC bounds (no offset applied) | med; stability |
| 5 | `disable_cuda_p2=1 gpc_clk_offset_mhz=100 mem_clk_offset_mhz=500` | combined conservative step (zero bounds on this card) | med |
| 6 | live NVML `-lgc/-lmc` on a running session (no reload) | informational: whether 580 GSP-RM Turing accepts live controls | low |

When changing offsets without a reload, use this procedure for every arm. Reading a parameter back shows
the requested value, not what the GPU has applied: sysfs writes are synced by an asynchronous work item
(`gpu_owner.c`) that can run between two writes, and the sync can fail. Keep the GPU open
throughout (persistence mode on), and apply one change at a time `[A]`:

Write only the per-GPU maps, `mem_clk_offset_map` and `gpc_clk_offset_map` under
`/sys/module/nvidia_rs/parameters/`, and leave `mem_clk_offset_mhz` and `gpc_clk_offset_mhz` unchanged: a
global write changes the target of every GPU that has no matching map entry. To set a value for the tested
GPU, read the map, remove any full entry for this GPU (`0000:01:00.0`), and write the map back with
`0000:01:00.0=<MHz>` at the end. Keep all other entries, including a short one (`01:00.0`), which also matches
the same bus and device in other PCI domains. The last match wins (`hbm_clock.rs`), and a map entry
overrides the global value. The map is one shared value: make sure that nobody else, person or service, writes it
or sets an offset through NVML, from before the NVML clear and readback below until the measurement is finished. Otherwise their change
is lost, or yours is while you measure.

If an offset was set through NVML before, clear it through NVML first and read it back: writing `0` to a map does not
clear an offset that sysfs did not set.

1. **Clear the memory offset:** set `0` in `mem_clk_offset_map` and confirm the clear (below).
2. **Then clear the GPC offset** the same way in `gpc_clk_offset_map`, and confirm it. Memory goes first
   because a new GPC value could otherwise be applied together with the previous arm's memory value. A value
   left by an earlier arm persists: running arm 4 directly after arm 3 without these steps leaves memory at
   `1000` and tests both offsets.
3. **Set the arm's non-zero offsets** in the maps, one at a time, confirming each before the next.
4. **Read back** both maps, then measure.

To confirm a write, look for a new dmesg line `GSP clock offsets (gpc_khz, mclk_khz, mask, status)` logged
after it (`ga10x.rs`) with the tested GPU's PCI address in its prefix: a write syncs every active
GPU, and each GPU that sends a change logs its own line. Its fields are hexadecimal. The mask must include the domain written (`1`
GPC, `2` memory), the status must be `0`, and that domain's kHz value must be `0` for a clear or the
expected clamped value otherwise (GPC `+100` MHz is `186a0`; memory `500` is `3d090`). A domain not in
the mask was not written by that sync, whatever its kHz field shows.

Since #2340 (`4fe2d137`), `master` also logs `GSP clock offset gpc|mclk limited by the VBIOS (asked, clamped,
min, max kHz)` after a successful GET_CONTROL when the VBIOS range cuts a request short. For a request on a
`[0, 0]` domain, that line with `clamped` = 0 confirms that GET_CONTROL succeeded and that this
domain's offset was cut to zero. It does not say whether a SET_CONTROL was sent: a request on the other domain
can still send one. It also does not prove that the driver selected the domain for clamping: the line also appears when
GET_CONTROL leaves out the domain's bit. The rest of this section applies to older
builds, like the one used for the probe below, and to a run where that line is missing.

Two cases log no offsets line: clearing a domain that sysfs holds no offset on (none applied earlier, or
only a zero-clamped request), and requesting a value on a domain whose bounds are `[0, 0]`. That domain's
`GSP clock VBIOS bounds ...` line shows the bounds, but not that the request was clamped to zero: if the
driver's GET_CONTROL call fails after the bounds are read, it also sends nothing and logs no offsets line.
The offset is not applied either way, so record the result as "bounds `[0, 0]`, nothing sent", not as a
confirmed clamp. Current master prints the bounds lines only if an offset was already configured when the GPU
was first opened, so to get them, reload with the offset as a module parameter. In any other case (no
expected line after a few seconds, or a non-zero status), do not measure. A zero write clears only an offset
that sysfs set, not one set through NVML.

The VBIOS clamp itself is exercised by offline host unit tests for `clamp_khz` and
`patch_control_offsets`; no live negative-control arm is needed.

Caveats from other Turing/Ada reports: the VBIOS clamp is not a safety guarantee — on AD106 the bounds
read `[-1000000,+1000000]` kHz GPC / `[-1000000,+3000000]` kHz MCLK and `+400` MHz GPC alone caused an MMU
fault + RC (`docs/FIELD-REPORT-rtx-4070-mobile-ad106.md:51-57`). Start with one small memory step, never
combine a large GPC and memory step, and watch dmesg after each arm. The gap that
620 GSP-RM is not wired on Turing is documented in the TU102 field report (PR #1861 and follow-ups) and is out
of scope for this clock note.

## Live probe result (approved live probe, VFIO guest, 2026-12-17) `[O]`

The user approved the live probe; it ran in a VFIO guest with nvdriver `master` plus the two follow-up fixes (matched 580.178.04
userspace/GSP-RM, fan 100 %, `-pm 1` + `-pl 220` read back as 220 W, abort at >=82 °C under the historical envelope that applied before the rule was raised to >= 90 °C or
(slowdown temperature - 2 °C), no register/VBIOS writes) and `disable_cuda_p2=1`:

| Arm (loaded module parameters) | Read GB/s | Copy GB/s | fp32 GFLOPS | P-state / mem | Temp max | GSP clock log |
|---|---:|---:|---:|---|---:|---|
| 1: `disable_cuda_p2=1` | 659.0 | 546.3 | 15771.0 | P0 / 7000 | 75 °C | none (no offsets requested) |
| 2: + `mem_clk_offset_mhz=500` | 659.1 | 545.4 | 15923.6 | P0 / 7000 | 69 °C | `bounds gpc 0 0 0 0`, `bounds mclk 0 0 1 0`; no offsets line |
| 4: + `gpc_clk_offset_mhz=100` | 659.1 | 545.5 | 15896.2 | P0 / 7000 | 71 °C | same zero bounds; no offsets line |

- `0x2080_9029` returns both programmable domains (GPCCLK index 0, MCLK index 1), but their
  `freq_delta_min_khz..freq_delta_max_khz` bounds are **0..0 kHz** on this TU102 card/VBIOS/GFW.
  With these bounds `DomainRange::clamp_khz` would clamp the requested +500 MHz effective MCLK / +100 MHz
  GPCCLK offsets to 0 kHz. The logs do not show that this happened: `0x2080_9030` GET_CONTROL status was not
  recorded, and both a failed GET_CONTROL and a zero clamp send no `0x2080_d031` SET_CONTROL and log no
  `GSP clock offsets ...` line. The result is "bounds `[0, 0]`, nothing sent".
- Within noise the three arms are identical: the parameters had no measurable effect here. No Xid,
  MMU fault, RC, CUDA error or temperature abort occurred; teardown was clean (`rmmod` 0, `fwsec-sb` 0 0,
  `booter-unload` result 0, WPR2 hi 0) and stock 580.178.04 restored.
- This matches the earlier `[T]` observation that the Quadro RTX 6000 offers a `0 - 0` clock-offset range
  under stock. Working runtime core/memory offset support on TU102 would therefore need a new user-approved
  design that either sends offsets beyond these zero VBIOS bounds (if GSP-RM accepts them) or finds another
  GSP-RM path; simply passing the existing module parameters cannot change clocks on this card.

## Approval items

- **Live offset probe (TU102) — approved and executed:** result above: domains exposed but VBIOS
  bounds are `[0, 0]` kHz; existing clamped offset parameters are no-ops on this card. Any attempt to bypass
  or override the zero bounds is a separate approval item (not attempted).
- **Anything beyond the GSP-RM controls:** raw PLL/NDIV/voltage register work, VBIOS V/F edits,
  or fan-curve overrides are out of scope for nvdriver (upstream safety rules / user decision); the GV100
  NDIV code is not applicable to GSP-RM Turing and would need a separate design and explicit user approval.

## References

- `src/nvidia/kernel/ga10x.rs` (`apply_clock_offsets_locked`, `apply_gpc_clk_max_locked`,
  `sync_clock_overrides_locked`, `publish_facts`), `ga10x_adapter.c`
- `src/nvidia/src/gpu/gsp_clk_offset.rs` (`clamp_khz`, `parse_prog_domains`,
  `patch_control_offsets_with_reset`, `ClkDomainTracker`, `encode_gpc_clk_max_ceiling`)
- `kernel-open/nvidia/gpu_owner.c` (`disable_cuda_p2`, `gpc_clk_offset_mhz`, `mem_clk_offset_mhz`,
  `gpc_clk_max_mhz`, `*_map`, `v100_hbm_ndiv`, `v100_p0_gpc_ndiv`, `v100_pmu_power`),
  `src/nvidia/kernel/pmu_bringup.rs`
- `src/nvidia/src/gpu/hbm_clock.rs`, `docs/PARITY_AND_UNLOCKS.md`, `docs/v100-notes.md`
- TU102 field report in PR #1861 and follow-ups (bring-up, matched 580, CUDA matrix),
  `docs/FIELD-REPORT-rtx-4060-ad107-desktop-video.md`, `docs/FIELD-REPORT-rtx-4070-mobile-ad106.md`
  (clock offset precedent and 220 W/power-cap caveats)
