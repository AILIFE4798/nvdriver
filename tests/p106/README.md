# P106 / GP106 hardware test kit

Prepared for the arrival of three NVIDIA P106 cards (`P106-090` `10de:1c09`,
`P106-100` `10de:1c07`). It follows the upstream rules (`AGENTS.md`,
`docs/GPU_BRINGUP_GUIDE.md`): every `/dev/nvidia*` command carries its own
`timeout`, the health gate runs before touching a card, a timeout is a stop
signal, and a stock pass is only a baseline.

## Files

| Path | Purpose |
|---|---|
| `p106_inventory.py` | Read-only sysfs inventory of the NVIDIA GPUs; marks P106 / GP106 cards and captures link state, IOMMU group, BARs, hwmon, `/proc/driver/nvidia/gpus/<bdf>/information`. Never opens `/dev/nvidia*` unless `--with-smi` is given. |
| `p106_hw_suite.py` | `plan` (this matrix), `health` (taint / D-state / holders gate), `inventory`, `offline` (offline gate + workload builds), `baseline` (stock 580 baseline), `self-test`. |
| `p106_cuda_bench.py` | `sm_61` CUDA Driver API micro-benchmark (256 MiB D2D copy, memset, FP32 FMA) with data checks, JSON results. No torch/nvcc needed. |
| `native_hello.sm61.ptx` | `native_hello` kernel from `tests/hardware/native_hello.cu` targeted at `.target sm_61`. `cuModuleLoad` accepts PTX text, so `cuda-parity-suite` has its native cubin argument on P106 without nvcc. |
| `../../tools/cuda_parity_suite.c` | Upstream parity suite; its inline sm_70 PTX is retargeted to the device's sm_XY and WMMA is skipped below sm_70. Built by `offline` into `target/hardware-hello/cuda-parity-suite`. |

The new `nv-rs-rmapi-probe` crate (upstream master, PR #2212) is built by
`offline` into `target/debug/nv-rs-rmapi-probe`; it performs the first-client
handshake on `/dev/nvidia-rs-rmapi-gpu<minor>` and prints `SKIP` when no node
exists.

## Matrix (three P106 cards)

Run `python3 tests/p106/p106_hw_suite.py plan` for the command list. The order
is fixed:

| Stage | What | Pass | Stop |
|---|---|---|---|
| 0 offline | `sh tools/validate_all.sh --offline`; `p106_hw_suite.py offline --no-gate` | gate rc 0, `offline.json` `passed: true` | any FAIL step, missing `native_hello.sm61.ptx`, suite build failure |
| 1 arrival | `health`; `p106_inventory.py --with-smi` | `health ok`, inventory lists the 3 P106 cards with serial/UUID/VBIOS/link, IOMMU groups recorded | `health` exit 3 (taint MCE/BAD_PAGE/DIE/SOFTLOCKUP or D-state NVIDIA task); D-state task => do not open `/dev/nvidia*` again |
| 2 stock baseline | `sudo python3 tests/p106/p106_hw_suite.py baseline --runs 3` (root is required: the holder scan is fail-closed; nvidia-smi `-q -x` + `p106_cuda_bench.py` per card, `CUDA_VISIBLE_DEVICES` not needed because the bench selects the card by BDF; requires verified absence of `/dev/nvidia*` holders — `fuser` must exit 1 with empty stderr) | holders verified absent, both XML and bench `passed: true` with `bdf_verified` for every card | holders not verified absent (any `fuser` diagnostic on stderr counts as unverified); any XML/bench failure, timeout or Ctrl-C — the run kills the child group, stops issuing GPU commands and keeps the partial report (Ctrl-C exits 130); record it and re-check on stock before touching a driver |
| 3 VFIO guest | `run_vfio_guest.py --bdf <BDF> --driver stock` then `--driver rust`; same `--cmd`; then all 3 BDFs in one guest | `report.json` `state: passed`, serial log has the suite JSON `passed: true` and the unload marker | guest error/timeout (`report.json` `state: timed_out`/`failed`); do not retry the same command without reading the serial log |
| 4 bare-metal bring-up | one card at a time, after udev/holders gates; insmod, `nv-rs-rmapi-probe`, bench and parity suite through `rmapi_namespace_launcher.py`, clean unload | module load, probe handshake, suite/bench `passed: true`, `rmmod` rc 0, stock works again after a reboot | any timeout, new oops/taint bit, D-state task, dmesg bring-up error |
| 5 clocks / telemetry | `nvdriver` hwmon (P8 idle, P0 under load), bring-up notes, `tools/gp106/check.sh mclk` | P8 idle and P0 boost fields match the stock baseline within the documented spread; P0 memory clock moves to ~4007 MHz (`gm107_clock` P106-090 stock P0); power cap 75 W | missing `nvdriver` hwmon node, clocks stuck at boot values, P0 not reached under load |
| 6 three-card | 3-card guest, then `sudo python3 tests/p106/p106_hw_suite.py three-card --expect-bdf ...` (per BDF: node resolved from its current `Device Minor`; the next launcher starts only after the previous card's bench wrote `--ready-file` = device open + CUDA context; the bench holds that live CUDA context until the runner writes its `--release-file` after all cards reported ready and all launchers are still alive; fresh run dir; `--bdf` passed to both launcher and bench), then repeated load/unload cycles | `THREE-CARD: PASS` — each card's bench JSON `passed` with `bdf_verified` and `release_observed`, exactly one log per expected BDF in the fresh run dir, distinct BDFs and UUIDs, all launcher exit codes 0; `verdict` over that dir prints PASS; `health` stays ok after every cycle | any launcher/bench failure or timeout, a card's open not reported within `--open-timeout` (remaining cards are not opened), a matched log without JSON, unexpected/duplicate BDF or UUID, D-state or taint after a cycle |
| 7 evidence | logs under `reports/p106-hw-<date>/` with `[O]`/`[A]`/`[D]`/`[E]` tags | stock and rust arms kept separate | — |

Stage 6 caveats: `three-card` establishes enumeration, the current BDF-to-node
mapping (each bench reads its own PCI bus id back with `cuDeviceGetPCIBusId`
and records the UUID), each card's own data checks (D2D head+tail, memset, FMA
over the launched output with every sampled FMA value nonzero and finite) and
the host-wide stop rule between GPU opens (a failed or wedged open kills the
other launcher groups and skips the remaining cards; per-job timeouts bound
interruptible work but cannot cancel a task blocked in the kernel). Context
overlap is established by the release handshake: each bench keeps its CUDA
context alive until the runner writes its `--release-file`, and the runner
writes those files only after the last card reported ready with every launcher
still alive; each bench records `release_observed` after that wait (bounded by
`--release-timeout`), so process liveness at the check is a live context, not a
post-destroy straggler. The
concurrent benches do **not** by themselves prove per-card memory or context
isolation: a cross-card corruption would surface as a bench data mismatch or a
CUDA error, and an isolation verdict needs the per-card checks plus the
`THREE-CARD: PASS` above — anything stronger is a separate experiment.

### Expected P106-090 reference points (from the 2026-12-17 parity report)

- GPU `10de:1c09`, 6 GiB GDDR5, VBIOS `86.06.5B.00.0A`, compute capability 6.1,
  PCIe `2.5 GT/s x4` in that machine; power cap `75 W`.
- Stock at P0: SM ~`1873 MHz`, memory ~`4006 MHz`; Max Clocks `1911/4004 MHz`.
- Stock CUDA micro-bench: D2D `79.6 GB/s`, memset `174.6 GB/s`, FP32 FMA
  `2.02 TFLOP/s`. These are the comparison points for `p106_cuda_bench.py`,
  not hard thresholds; always compare against the stage-2 stock run on the same
  cards.
- The reference stack programmed SM target `1874 MHz` (`4c4701a1 = 0x003928d0`)
  and VFE `1.06875 V` (`4c4701a4 = 0x00103664`); memory P0 was inferred from the
  matched D2D bandwidth because the old branch telemetry was stale (fixed by
  upstream #1762/#1787 on master).
- `nvidia_rs` hwmon node is named `nvdriver`; stock `nvidia.ko` registers no
  hwmon node. Telemetry fields: `pstate`, `gpc_clock_mhz`, `mem_clock_mhz`,
  `in0_input` (mV), `power1_average` (uW), `power1_cap` (uW), `temp1_input`,
  `temp1_max`, `temp1_crit` (mC), `gpu_util_pct`, `mem_util_pct`.

### Known state of plain upstream master for P106 (2026-12-22)

- `cuCtxCreate_v2` on a P106-090 still returns `999` on plain master
  ([#1593](https://github.com/nvdriver/nvdriver/issues/1593)); the working
  GP106 signed-PMU + MCLK runtime lives in the pending #332 stack. On a plain
  master rust arm, record the first failing CUDA call/status as the expected
  blocker instead of treating it as a kit bug. Once the P106 stack lands,
  stages 3-6 are the acceptance suite.
- GP106 firmware: the pre-GSP pack (`gp10x.fw`, `gp107-acr.fw`, `gp107-pmu.fw`
  for 580.178.04) must be staged under `/lib/firmware/nvidia-rs/580.178.04/`
  (`./install.sh` or `tools/extract_*` do this); check before stage 4.
- P106-only module parameters on the P106 stack
  (`gp107_pmu_runtime_clock_control=1`, `gp10x_boost3=0`, `gp10x_fan_pmu=0`)
  exist only on trees that declare them — add them to `--modparams` only after
  `grep -rn gp107_pmu_runtime_clock_control kernel-open/`. Never pass a
  parameter the tree does not declare: insmod fails.
- The multi-GPU guest binds every group member of the passed BDFs; verify
  `ls /sys/bus/pci/devices/<bdf>/iommu_group/devices` first. P106 has no NVLink;
  multi-card tests are concurrent independent PCIe cards, not P2P/NVLink.

## Bare-metal swap notes (stage 4)

The exact sequence is in `docs/GPU_BRINGUP_GUIDE.md` §4-5 and the P106-090 field
report. Short form, one card at a time, all in one root shell:

1. `health` exit 0; `sudo fuser -v /dev/nvidia* /dev/dri/card* /dev/dri/renderD*`
   prints nothing (a fuser error other than "no holders" is unverified -> stop).
2. Record `systemctl is-active nvidia-persistenced.service` and `lsmod | grep
   '^nvidia'`; stop persistenced only if it was active.
3. `udevadm settle --timeout=10`; wrap the swap in a shell with
   `trap 'udevadm control --start-exec-queue' EXIT`, then
   `udevadm control --stop-exec-queue`, `rmmod nvidia_uvm nvidia_drm
   nvidia_modeset nvidia`.
4. `insmod kernel-open/nvidia_rs.ko pci_target=<BDF> driver_version=<ver>
   runtime_engines=1` (plus P106 stack params only if the tree declares them).
5. `timeout 15 target/debug/nv-rs-rmapi-probe`; inspect this run's dmesg notes
   and `/proc/driver/nvidia/gpus/<BDF>/information` (`Device Minor`).
6. Run `p106_cuda_bench.py` and `cuda-parity-suite` through
   `rmapi_namespace_launcher.py` with `--gpu-node 0=/dev/nvidia-rs-rmapi-gpu<minor>
   --bdf 0=<BDF>`, each in its own `timeout`.
7. Teardown: `echo <BDF> > /sys/bus/pci/drivers/nvidia_rs/unbind`; `rmmod
   nvidia_rs`. Do not load the stock modules on a card that `nvidia_rs` or
   `vfio-pci` touched in this boot (`AGENTS.md`): reboot to return to stock, then
   restart persistenced only if it was active and verify `timeout 15 nvidia-smi`.
8. Re-run `health` after every cycle. A D-state task, a hang or a taint `DIE`
   bit ends the session; do not open `/dev/nvidia*` again until the host is
   clean (see `AGENTS.md` §2).

## Quick commands

```sh
python3 tests/p106/p106_hw_suite.py self-test
python3 tests/p106/p106_inventory.py --self-test
python3 tests/p106/p106_cuda_bench.py --self-test
python3 tests/p106/p106_hw_suite.py plan
python3 tests/p106/p106_hw_suite.py offline --no-gate     # build workloads only
python3 tests/p106/p106_hw_suite.py offline               # full offline gate
python3 tests/p106/p106_hw_suite.py health
sudo python3 tests/p106/p106_hw_suite.py baseline --runs 3
sudo python3 tests/p106/p106_hw_suite.py three-card --runs 3 --expect-bdf 0000:01:00.0 --expect-bdf 0000:02:00.0 --expect-bdf 0000:04:00.0
python3 tests/p106/p106_hw_suite.py verdict --dir target/p106-hw/<RUN> --count 3
```

Results land under `target/p106-hw/<UTC stamp>/` (`health.json`,
`inventory.json`, `offline.json`, `baseline-stock/baseline.json`, XML/logs).
Copy the evidence bundle to `reports/p106-hw-<date>/` for a PR; do not edit
generated evidence by hand.
