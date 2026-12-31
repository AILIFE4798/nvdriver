# Field report: Quadro RTX 6000 (TU102, 24 GiB) in a VFIO guest, Debian 13 Linux 6.12.122: GSP-RM `580.178.04` bring-up and CUDA parity vs stock `620.73.04`

Status: **observed on physical silicon, 2026-12-17.** This is first bring-up evidence on bare `master`
`c25c91a14c5b8140aca4f0f34fd9393e9a58780b` for a Quadro RTX 6000 (TU102GL, `10de:1e30`). The main results
are on the unmodified tree: default `ga10x_gsp=1` (GSP-RM `580.178.04`) boots, exposes the card through
unmodified 620.73.04 userspace, runs a CUDA context and kernels, matches stock memory bandwidth, and unloads
cleanly. `[O]` = observed on this hardware, `[T]` = stock driver observed on the same hardware, `[A]` = derived
from source or arithmetic, not measured.

Redacted: hostnames, user names, LAN addresses, local paths, GPU UUID, filesystem UUIDs, kernel pointers.

## GPU, PCI ID, VBIOS and VRAM `[O]`

| Item | Observed |
|---|---|
| GPU | NVIDIA Quadro RTX 6000, `10de:1e30`, subsystem `10de:12ba`, rev a1 (`TU102GL [Quadro RTX 6000/8000]`) |
| Other functions | `01:00.1` HDA `10de:10f7`, `01:00.2` USB 3.1 `10de:1ad6`, `01:00.3` UCSI `10de:1ad7` |
| VRAM | 24576 MiB / 24 GiB GDDR6; `cuDeviceTotalMem` reports 25.3 GB from `cudaload` |
| VBIOS | `90.02.4A.00.02`; board `900-5G150-0050-000`; GPU part `1E30-875-A1`; Inforom image `G150.0510.00.02` |
| BARs | BAR0 16 MiB, BAR1 256 MiB, BAR3 32 MiB, BAR5 128 B, ROM 512 KiB |
| PCIe link in guest | 8 GT/s x16 (Gen3 x16) |
| PMC/GSP identity | `PMC_BOOT_0 162000a1`; GFW boot `3ff`; WPR2 hi `0` at attach; GSP debug fuse `1` (prod) |
| ECC | Disabled (stock `nvidia-smi -q`), no ECC error counters |
| Cooling | one fan; this is the bad-cooler unit, run with stock fan 100 % and 220 W cap |

## Test environment

- A disposable **VFIO guest** on the test host: KVM, 4 vCPU, 16 GiB RAM. The GPU and its sibling
  functions (`01:00.0`–`.3`) are passed through as `0000:01:00.0`; the guest is headless (no monitor on the GPU).
- Guest kernel: Debian 13, **`6.12.122+deb13-cloud-amd64`** (`6.12.122-1`). The guest rebooted and received
  `linux-image-cloud-amd64` 6.12.122 at the start of this session (the earlier 6.12.107 kernel is not the one
  reported here); matching `linux-headers-6.12.122+deb13-cloud-amd64` and `linux-headers-6.12.122+deb13-common`
  (`6.12.122-1`) were installed. GCC 14.2.0.
- nvdriver: bare `origin/master` **`c25c91a14c5b8140aca4f0f34fd9393e9a58780b`**, clean source tree. `rustc`
  1.100.0 with the pinned `rust-toolchain.toml`. Built against the guest's exact 6.12.122 headers
  (header tree copied from the guest; register/vermagic match):
  - `nvidia_rs.ko` sha256 `3b010fa705f34a3954812507eff28a0c4222e292221a0471eec2da328be6671e`, srcversion
    `89FDEC010594AD50EBA831D`, vermagic `6.12.122+deb13-cloud-amd64 SMP preempt mod_unload modversions`,
    module `version` 0.3.2. Loaded; companions not loaded.
  - `nvidia_rs_modeset.ko` sha256 `24ee5bd8e2592616d7a7b0943def493323b79388142e6bd4b38db6c5fcf8ed1a`;
    `nvidia_rs_peermem.ko` sha256 `d7fef54c6520f95edb249f742b514b4d2f12c0653a4582bd62528321575ff48c`.
  - `tools/check_kernel_module.py`: `"passed": true`, `largest_stack: 1016`, `ibt_gate_enforced: true`,
    980 data relocations to code with 0 without `endbr64`, 0 GOT relocations, 0 Rust `memcpy`/`memset`/
    `memmove` calls.
- Offline gate on the base `c25c91a1` tree (module build against 6.12.122 headers): `make check` rc 0;
  `cargo test --workspace` rc 0; `make modules` rc 0 (232 s) and `check_kernel_module.py` pass;
  `python3 -m unittest discover -s tests/offline` rc 0 (1071 tests OK, 113 skipped); `ruff` error subset
  (`E9,F63,F7,F82`, CONTRIBUTING exclusions) rc 0.
- Firmware, all suffixed `tu10x`:
  - `/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin`: sha256
    `369602eb3c63a398c0532052317938389a3d29e0f5660179dd15b47cda177df2` (nvdriver-firmware release
    `linux-v580.178.04` archive, sha256 `90fb51959d7363dc9f6c9d2944a9a5f1e648b674ccd7b88a1b1649ff3bcc1919`).
  - `/lib/firmware/nvidia/620.73.04/gsp_tu10x.bin`: sha256
    `29e794f2826c441390a24d92b65476e18000e256a036b075a98b14002fc4693d`; `ucodes_tu10x.bin`: sha256
    `ea49202bbab8edd513d532d6b6c5ca1d88475311fb224e0ac9bdba61035060b5` (both installed by the stock
    620.73.04 `.run`).
- Userspace: NVIDIA **620.73.04** (`nvidia-smi` KMD 620.73.04, CUDA UMD 13.5), the stock install in this guest.
  The 620.73.04 installer sha256 is
  `b5f2e2d5da8435b32539304015b89bf7eb22fe0aec8cd6905b7a6e8a9f9b8f1b`. Only 620.73.04 userspace was
  available: the NVIDIA download hosts were unreachable from the build host and guest, so the 580.178.04
  `.run` userspace was not used (see the cross-version note below).
- Stock baseline `[T]`: NVIDIA **620.73.04 open kernel modules**, same card, same guest, same boot
  (`6.12.122`). The related `.run` background is the same 620.73.04 package.
- Safety: before every stock-driver baseline run, fan 100 % was requested via
  `nvmlDeviceSetFanSpeed_v2` and read back (98–100 %), and the power limit was lowered from 260 W to
  220 W with `nvidia-smi -pl 220`. The stock runs stayed at or below 67 °C. While nvdriver was loaded,
  the 620.73.04 userspace could not set the power limit (`Changing power management limit is not supported
  in current scope`) or fan (`Invalid Argument`), and this cloud kernel has no `/sys/class/hwmon`; the
  module reload also leaves the board power cap at its 260 W default. Growth of every nvdriver load was
  therefore bounded to <= 4 s (<= 60 s permitted when fan control is unavailable), and no Xid, `BUG:`,
  `Oops`, `WARNING:` or hung task appeared on any arm. The absence of telemetry under nvdriver is listed
  under limitations.

## Milestones reached `[O]`

- [x] `nvidia_rs.ko` loads and binds `0000:01:00.0` (`pci_target=0000:01:00.0`, `runtime_engines=1`,
      `uvm_sysfs_compat=1`, `driver_version=620.73.04`).
- [x] First open runs the Turing FWSEC-FRTS / SEC2 booter / GSP-RM `580.178.04` sequence from the bundled
      TU102 images and reaches GSP-RM.
- [x] Static heap sees the full 24 GiB (`FB length 0x600000000`), a 256 MiB BAR1 window, GR0/CE/NVDEC/NVENC
      runlists, and the `COPY2` (`0xc5b5`) CE scrubber.
- [x] `nvidia-smi -L`, `nvidia-smi`, `nvidia-smi -q` and `nvidia-smi -q -x` enumerate the Quadro RTX 6000
      through unmodified 620.73.04 userspace (telemetry fields affected by 620-vs-580 are itemized below).
- [x] CUDA context and kernels work through `libcuda.so.1` 620.73.04; `cudaload` read and copy bandwidth
      match stock on the same guest.
- [x] Clean unbind + `rmmod nvidia_rs`, then stock 620.73.04 modules re-load and report the card; no reboot
      was needed.

## Bring-up (default path, `ga10x_gsp=1`, GSP-RM `580.178.04`) `[O]`

Selected first-open lines (full load in the sanitized run logs):

```
nvidia_rs 0000:01:00.0: bringup note 47530002 00000001
nvidia_rs 0000:01:00.0: bringup note 47530001 00000001
nvidia_rs 0000:01:00.0: ga10x: GSP-RM 580 (gsp_abi is for gsp_bringup's path, not this one; driver_version picks 580.178.04 or 580.196.07) 0 0 0 0
nvidia_rs 0000:01:00.0: ga10x: GSP-RM release (580.196.07 = 1, else 580.178.04) 0 0 0 0
nvidia_rs 0000:01:00.0: ga10x: PMC_BOOT_0, GFW boot, WPR2 hi, GSP debug fuse 162000a1 3ff 0 1
nvidia_rs 0000:01:00.0: ga10x: VBIOS: image0, image 0xe0 at, FWSEC V2 desc, IMEM bytes f200 20200 3e6b8 9a00
nvidia_rs 0000:01:00.0: ga10x: FWSEC built (command, cmd buffer at DMEM, IMEM, DMEM) 19 3b0 9a00 3f0
nvidia_rs 0000:01:00.0: ga10x: gsp_ga10x.bin: .fwimage bytes, pages, table pages, signature bytes 1d0eea0 1d0f f 1000
nvidia_rs 0000:01:00.0: ga10x: LibOS args, queues (dma, PTEs, entries) 1a97000 1b00000 81 3f
nvidia_rs 0000:01:00.0: ga10x: sysinfo (hypervisor, passthru, fhb vid:did, up_aspm_dis) 3 1 808629c0 0
nvidia_rs 0000:01:00.0: ga10x: WPR2: start, heap, ELF, FRTS 5f7400000 5f7500000 5fe0f0000 5ffe00000
nvidia_rs 0000:01:00.0: ga10x: pre-GSP tensor speed-select probe (rate, plm, ss0, readout) 1 ffffff8f 20000027 0
nvidia_rs 0000:01:00.0: ga10x: fwsec-frts (halted, mbox0, mbox1, falcon) 1 0 0 110000
nvidia_rs 0000:01:00.0: ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 5ffe000 5ffee00
nvidia_rs 0000:01:00.0: ga10x: booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000
nvidia_rs 0000:01:00.0: ga10x: sequencer: writes, modifies, polls, other 9e 0 1 6
nvidia_rs 0000:01:00.0: ga10x: GSP-RM up: ms after booter-load, result 502 0 0 0
nvidia_rs 0000:01:00.0: ga10x: static info: FB length, heap base, limit, BAR1 root 600000000 8f40000 5f3b6ffff 5f7254000
nvidia_rs 0000:01:00.0: ga10x: static info: internal client, device, subdevice, engineCaps[0] c2000006 abcd0080 abcd2080 8083e02
nvidia_rs 0000:01:00.0: ga10x: GR0 context buffers: main, PM, patch, FECS event 167000 f200 5000 10000
nvidia_rs 0000:01:00.0: ga10x: heap split: user video memory from, to, kernel-side from, to 8f40000 5ec3fffff 5ec400000 5f3a00000
nvidia_rs 0000:01:00.0: ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
nvidia_rs 0000:01:00.0: ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 10000000 5f39fe000 5f39fd000 5f7254000
nvidia_rs 0000:01:00.0: ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 0 8 1 2
nvidia_rs 0000:01:00.0: ga10x: CE scrubber active (engine, class, chid, token) b c5b5 8 80008
nvidia_rs 0000:01:00.0: ga10x: CE scrubber: client heap zero queued, allocs wait for its chunks (bytes, chunks, last seq, base) 5e34c0000 18 19 8f40000
nvidia_rs 0000:01:00.0: ga10x: RUSD buffer linked (DMA address, status, default poll interval ms, 620 shadow) 1ac7000 0 1f4 1
```

- GSP-RM up **1282 ms** (`502` in the hexadecimal log line above, i.e. `0x502`) after booter-load; WPR2 hi was 0 at attach; `fwsec-frts` result/error 0 0;
  `booter-load` halted 1, mbox0/1 0 0.
- FB sees the full 24 GiB: `FB length 0x600000000`; user heap `0x8f40000..0x5ec3fffff`; BAR1 window
  256 MiB (`0x10000000`) with the identity check passing both ways.
- Full first-open output, the 620 userspace control errors, CUDA loads and the teardown are in the sanitized
  logs; representative teardown:

```
nvidia_rs 0000:01:00.0: ga10x: fwsec-sb (halted, mbox0, mbox1, falcon) 1 0 0 110000
nvidia_rs 0000:01:00.0: ga10x: fwsec-sb: result, status 0 0 0 0
nvidia_rs 0000:01:00.0: ga10x: booter-unload (halted, mbox0, mbox1, falcon) 1 0 ff 840000
nvidia_rs 0000:01:00.0: ga10x: booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0
```

- `rmmod nvidia_rs` returned 0; no `Xid`, `BUG:`, `Oops`, `WARNING:` or hung task appeared in the guest log.
  Stock `nvidia.ko` then loaded and enumerated the card normally.

## Parity table: nvdriver vs stock on the same guest `[O]` `[T]`

Both arms use the same card, same boot (`6.12.122+deb13-cloud-amd64`), same `cudaload` binary
(sha256 `3df49d02b22e99ee903e397db21dd5ff7c028803f22d32c1a17263a0e25371f4`, `sm_75`), stock 620.73.04
userspace and userspace libraries.

| | nvdriver `c25c91a1` (580.178.04 GSP-RM) | stock 620.73.04 (open modules) |
|---|---|---|
| GPU name / architecture | Quadro RTX 6000 / Turing | same |
| `nvidia-smi -L` | `GPU 0: Quadro RTX 6000 (UUID: ...)` | same |
| VBIOS / Serial / Board / ECC | `90.02.4A.00.02` / reported / `900-5G150-0050-000` / Disabled | same |
| `GSP Firmware Version` (`-q`) | **580.178.04** | 620.73.04 |
| FB total / BAR1 total | 24576 MiB / 256 MiB | 24576 MiB / 256 MiB |
| Fan / temperature / power in `nvidia-smi -q` | Fan 98 %; temperature and power `Invalid Argument` (14 fields; version mismatch is a possible contributor, matched-580 arm not tested) | full telemetry; 220 W cap set |
| CUDA context + kernel | works (`72` SMs, `25.3 GB`); `cudaload` runs | works |
| `cudaload read` (4 GB, 4 s) | **610.5 GB/s**, P2 6500 MHz (gfx 1905 MHz) | **610.7 GB/s**, P2 6500 MHz (gfx 1905–1920 MHz) |
| `cudaload copy` (4 GB, 4 s) | **511.4 GB/s**, P2 6500 MHz (gfx 1890–1905 MHz) | **511.4 GB/s**, P2 6500 MHz (gfx 1890–1905 MHz) |
| `cudaload fp32` (short sanity) | 2 s run: 16703 GFLOPS (duration differs) | 6 s run: 16058 GFLOPS, P2 6500 MHz, 216–229 W, 60–67 °C |
| Clean unload / stock restore | `rmmod` 0; stock re-loads | n/a |

Stock measurements used for the table (fresh on this kernel): read `P2 6500 MHz 98.7–178.1 W 44–53 °C`;
copy `P2 6500 MHz 169.0–171.5 W 53–57 °C`; fp32 `P2 6500 MHz 216.1–229.2 W 60–67 °C` (the last number is
the sampled power draw at a 220 W limit).

### Cross-version userspace note (R620 userspace + R580 GSP-RM) `[O]`

The only userspace installed in this guest is 620.73.04. With nvdriver's default 580.178.04 GSP-RM path and
620.73.04 userspace, `nvidia-smi`/`-q` enumerate the GPU and report identity, memory, VBIOS, ECC and clocks,
but 14 fields return `Invalid Argument` (GPU uptime, temperature, instantaneous power draw, requested power
limit/profiles, max graphics/SM/memory/video clocks) and the plain summary shows `ERR!` for power. The kernel
logs six rejected controls from the R620 caller:

```
rt RM_CONTROL cmd=0x2080014b status=0x57 size=5
rt RM_CONTROL cmd=0x20801357 status=0x56 size=4
rt RM_CONTROL cmd=0x2080a613 status=0x1f size=79936
rt RM_CONTROL cmd=0x2080a647 status=0x56 size=8
rt RM_CONTROL cmd=0x208f1105 status=0x56 size=8
rt RM_CONTROL cmd=0x2080853a status=0x1f size=17392
```

The rejected controls mix statuses: `0x2080a613` and `0x2080853a` are `0x1f` size rejects, while
`0x20801357`, `0x2080a647` and `0x208f1105` are `0x56` (not supported) and `0x2080014b` is `0x57`
(object not found). The GA102GL field report documents size mismatches for different controls, so this
resembles that 620-userspace-vs-580-GSP-RM mismatch; however, matched 580 userspace was not tested here
(the 580 userspace build was not available) and the TU102 statuses are not all size rejects. A version
mismatch is therefore a possible contributor, not an established cause of all 14 `Invalid Argument`
fields. CUDA (`libcuda.so.1` 620.73.04) still initialises and runs, so the memory-bandwidth parity above
is unaffected.

## What fails

### F-TU102-1: 620 GSP-RM does not boot on TU102 on bare `master` (`ga10x_gsp=0 gsp_abi=620`) `[O]`

The non-default `gsp_bringup` path was tried with the matching 620.73.04 userspace/ABI:

```
insmod nvidia_rs.ko pci_target=0000:01:00.0 runtime_engines=1 uvm_sysfs_compat=1 \
    ga10x_gsp=0 gsp_abi=620 driver_version=620.73.04
```

- First open logs stage 1, then a failed `nvidia/620.70.06/gsp_tu10x.bin` request (`-2`) despite
  `driver_version=620.73.04`, then loads the 620.73.04 image (`bringup note 47530003 00fed390`, i.e.
  16700304 bytes, the 620.73.04 `gsp_tu10x.bin` size), logs stage 2 and stops without FWSEC or GSP-RM `up`
  lines.
- Opening `/dev/nvidia-rs-rmapi-gpu0` (and its `/dev/nvidia0` bind) returns **`ETIMEDOUT` (110)** in about
  1.2 s; `nvidia-smi -L` prints `No devices found.`
- With no external `nvidia/tu102/gsp/booter_load-580.bin` staged the loader logs `-ENOENT` for that path;
  staging a TU102 booter file (from the repo's 580 table as `booter_load-580.bin`/`booter_unload-580.bin`,
  or a 620 booter pair extracted from `620.73.04`'s open `nvidia/nv-kernel.o_binary`) removes the `-ENOENT`
  but does not change the `ETIMEDOUT`.
- There is no hang, Xid or oops: unbind + `rmmod nvidia_rs` returns 0 and stock 620.73.04 modules re-load and
  enumerate the card without a reboot (unlike the GA102GL `ga10x_gsp=0` + `gsp_abi=620` attempt that needed a
  reboot).
- Code note `[A]`: `gsp_bringup.rs` requests releases with `releases_for_abi` (no `driver_version` hint) in
  `LoadedGspFirmware::request`, which explains the spurious 620.70.06 `-2` probe; and `booter_firmware_names`
  names the external TU102 booter `booter_load-580.bin` for every release. On the default `ga10x_gsp=1`
  path only 580.178.04/580.196.07 booters are bundled, so 620 Turing needs its own booter plumbing and boot
  validation before it can be claimed.
- Conclusion: **Turing 620 GSP-RM is not supported on bare `master` today**; the default 580.178.04 path is
  the one verified here.

### F-TU102-2: default ga10x path logs `gsp_ga10x.bin` when it loaded `gsp_tu10x.bin` on TU102 `[O]` `[A]`

The TU102 first-open log prints `ga10x: gsp_ga10x.bin: .fwimage bytes, ... 1d0eea0 1d0f f 1000`, although the
firmware selected and loaded for `Tu10x` is `gsp_tu10x.bin` (`gsp_image.rs`, `gsp_tu10x.bin` sha256 above).
The label is a hardcoded string in `src/nvidia/kernel/ga10x_gsp.rs:1817` (`b"gsp_ga10x.bin: .fwimage ..."`).
Cosmetic only; it does not affect boot.

## Minor observations

- `/sys/class/hwmon` does not exist on this guest kernel (`6.12.122+deb13-cloud-amd64`), so hwmon could not be
  used for telemetry even during the stock baseline; temperature/power in the stock runs came from
  `nvidia-smi`/NVML. This is a guest-kernel limitation, not a TU102 finding.
- `nvidia-smi -q` on the nvdriver arm reported `Fan Speed 98 %` while the stock fan loop was active, and
  `GSP Firmware Version 580.178.04` (confirming the default arm booted the 580 GSP release with 620 userspace).
- The `cudaload read` sample at the very end of the read window showed one `P0 7000 MHz` point while the
  process was exiting; the steady in-window samples and the read bandwidth matched stock (P2 6500 MHz,
  610.5 vs 610.7 GB/s).
- The guest kernel moved from `6.12.107+deb13-cloud-amd64` to `6.12.122+deb13-cloud-amd64` on the guest's reboot
  before this session; both module build and stock baseline above are on 6.12.122. Matching headers are needed
  for the module (`modinfo -F vermagic` verified).

## Suggested support-matrix update (for the maintainers to decide)

The `Quadro RTX / TITAN RTX / T-Series (RTX 8000–3000, T1200–T400)` row of the README support matrix still
rates Core 50 % and CUDA 25 %, based on historical Quadro RTX 6000 items `#39`/`#544` and no current
master TU102 Quadro live verification. This report provides live TU102 (Quadro RTX 6000, `10de:1e30`) VFIO
evidence on bare `master` `c25c91a1`: default GSP-RM `580.178.04` boot, `nvidia-smi`/`-q` enumeration,
CUDA context/kernels, memory-bandwidth parity with stock `620.73.04`, and clean unload/stock restore.

A possible edit (the report does not change the matrix itself):
- Core 50 % → 75 %: "Verified live GSP-RM 580.178.04 boot on Quadro RTX 6000 (TU102, VFIO, this report)".
- CUDA 25 % → 50 %: "CUDA context + kernel and memory-bandwidth parity with stock 620.73.04 on Quadro RTX
  6000 (TU102, VFIO, this report); full CUDA parity suite not run".
- Graphics and Display stay as they are: this was a headless VFIO guest with no monitor on the GPU.

Caveats for the maintainers: the live telemetry arm used 620.73.04 userspace against 580.178.04 GSP-RM
(14 `Invalid Argument` fields); 620 GSP-RM did not boot on TU102 (F-TU102-1); and the session did not test
a cold card before any stock driver load (the first nvdriver open followed a stock-module unload in the same
boot) or 580.196.07.

## Related work

- `#39` (historical Quadro RTX 6000 level-9 bring-up), `#436` (RTX 2060 TU106 live GSP-RM boot + CUDA parity),
  `#1535` (GTX 1650 TU117 VFIO field report) and `#637` (bare-metal GTX 1650) are the prior Turing points.
- `#771` reports TU102 GSP-RM `580.196.07`; this report is the default `580.178.04` path only.
- `#799` / `#436` list the `gsp_ga10x.bin` label on Turing; F-TU102-2 is the same cosmetic class on
  `ga10x_gsp.rs`.
- The GA102GL field report (`docs/FIELD-REPORT-rtx-a4500-ga102gl.md`) documents the R620-userspace-vs-580
  controls and the `ga10x_gsp=0` + `gsp_abi=620` timeout on another chip; this report records a similar
  cross-version symptom on TU102, with different rejected controls, and the TU102 620 attempt's clean recovery.
- `#1252` (cold `booter-load` `mbox0=0xb` on laptop TU117M/TU116/TU106M) was not encountered on this desktop
  TU102; the card's first nvdriver open here was warm after stock unload, so this report does not claim a
  cold-boot result.

## Limitations

- VFIO guest only; not tested: bare-metal boot, cold GPU power-on before any stock driver, display/modeset
  (no monitor on the GPU), Vulkan/graphics, Vulkan/GL, NVENC/NVDEC, CUDA parity suite, cuBLAS/cuFFT/cuDNN,
  multi-process stress, suspend/resume, ECC error injection, multi-GPU, or 580.196.07.
- Only 620.73.04 userspace was available, so the 580-arm telemetry is cross-version; no 580.178.04 userspace
  arm was run.
- While nvdriver was loaded the 620 userspace could not set the fan or 220 W cap and this kernel has no
  hwmon; all nvdriver loads were therefore short (4 s read/copy, 2 s fp32) and no GPU temperature inside
  those windows was recorded. The stock runs stayed <= 67 °C at fan 100 % / 220 W.
- `cudaload` exercises a CUDA context and memory-bound kernels only; it is not the full CUDA parity suite.

## Raw data

Sanitized run logs (first-open dmesg, `nvidia-smi`/`-q` outputs, stock/cudaload baseline, 580-arm CUDA
samples, 620-arm attempt logs, build/module hashes, and the clean-recovery log) are kept with the work
deliverable and are available on request. GPU UUID, serial number, hostnames and local paths are redacted.
