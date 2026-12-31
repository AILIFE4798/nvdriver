# Field report follow-up: Quadro RTX 6000 (TU102) in a VFIO guest, matched 580.178.04 userspace re-run

Status: **observed on physical silicon, 2026-12-17.** This follow-up to the base TU102 field report
`docs/FIELD-REPORT-quadro-rtx6000-tu102-vfio.md` (added by PR #1861; this PR depends on #1861) re-runs the
Quadro RTX 6000 (TU102GL, `10de:1e30`) checks
in the same Debian 13 `6.12.122` VFIO guest after switching from the shipped 620.73.04 userspace to the
matched 580.178.04 userspace stack. `[O]` = observed on this hardware, `[T]` = stock driver observed on the
same hardware.

## Matched 580.178.04 userspace re-run (follow-up, 2026-12-17) `[O]` `[T]`

After the first arm in `docs/FIELD-REPORT-quadro-rtx6000-tu102-vfio.md` (PR #1861), the VFIO guest was switched to the
NVIDIA **580.178.04** stack that nvdriver targets for parity, to separate cross-version user-space noise
from real nvdriver failures. The guest kernel was held at `6.12.122+deb13-cloud-amd64` (`apt-mark hold` on
the image/headers meta and versioned packages; unattended kernel upgrades disabled) so the test kernel stops
moving.

- Installed: `NVIDIA-Linux-x86_64-580.178.04.run`, sha256
  `5975a86ee45bffcb626f51ae33d1169b108186a2ea47ad651e72f13fa4b6d6f9` (NVIDIA's adjacent `.sha256` URL
  returned 404; the installer printed `Verifying archive integrity... OK` and reported no installer error).
  Installed with `-s -m=kernel-open --no-x-check --no-nouveau-check --disable-nouveau` for `6.12.122`; the
  620.73.04 `.run` and module hashes were kept for later comparisons. Stock 580 modules built:
  `nvidia.ko` sha256 `241a442f48df74d079b43f05399dba12d96e4fef1d52d2bc34093446c0d027d2`, `nvidia-uvm.ko`
  `a3898395…`, `nvidia-modeset.ko` `0db3a3f3…`, `nvidia-drm.ko` `9def447f…`, `nvidia-peermem.ko`
  `b034c041…`. Firmware `nvidia/580.178.04/gsp_tu10x.bin` is the same
  `369602eb3c63a398c0532052317938389a3d29e0f5660179dd15b47cda177df2` as in the base report.
- nvdriver build for this arm: `master` `c25c91a1` plus the two follow-up fixes (the `.fwimage` log label and the
  `gsp_bringup` `driver_version` probe hint), built for `6.12.122`; `nvidia_rs.ko` sha256
  `3429a61090823da2d284c245aa83afb27effb3addc8c0053c98d1fa78db682f6`, `check_kernel_module.py` pass.
  Loaded with `pci_target=0000:01:00.0 runtime_engines=1 uvm_sysfs_compat=1 driver_version=580.178.04`
  (default `ga10x_gsp=1`).
- Stock 580.178.04 baseline `[T]`: `nvidia-smi` reports Driver 580.178.04, CUDA 13.0; `nvidia-smi -q` has
  **0 `Invalid Argument`** fields and 68 `: N/A` lines (identical counts to the 620 stock log). With
  persistence mode off, `nvidia-smi -pl 220` printed success but the query still showed 260 W; after
  `nvidia-smi -pm 1`, Current/Requested Power Limit became 220 W and all stock loads below used it, fan
  98–100 %. `cudaload` (built with nvcc 13.2, `sm_75`) runs on this 580 driver/CUDA 13.0 UMD (minor-version
  compatibility) and measured: **read 610.5 GB/s, copy 511.5 GB/s, fp32 15927.6 GFLOPS**, P2 / 6500 MHz
  (gfx 1890–1905 read, 1875–1890 copy, 1740–1755 fp32), 168–182 W read / 172–174 W copy / 216.8–224.6 W fp32,
  max 72 °C.
- nvdriver, default options (`disable_cuda_p2=0`): first open now logs
  `ga10x: gsp_tu10x.bin: .fwimage bytes, ... 1d0eea0 1d0f f 1000` (log-label fix), FWSEC-FRTS `0 0`,
  booter-load `1 0 0 840000`, GSP-RM up **1283 ms** (`503` in the hexadecimal log line, i.e. `0x503`),
  result 0. `nvidia-smi -L` lists the Quadro RTX 6000;
  `nvidia-smi -q` reports `GSP Firmware Version 580.178.04`, 24576 MiB FB, 256 MiB BAR1, ECC disabled,
  Temperature 35 °C, Instantaneous Power Draw 67.35 W, Fan 97 %, valid max clocks and no `Invalid Argument`
  fields (**0 `Invalid Argument`, 68 `: N/A`** — the same count as stock 580). `-pm 1` + `-pl 220` then
  showed Current/Requested Power Limit 220 W, and `nvmlDeviceSetFanSpeed_v2` works under nvdriver with 580
  userspace (fan ramps to 98 %, slow under 580). The 620-userspace-only `0x1f` size-reject controls
  (`0x2080a613`, `0x2080853a`) are gone, and `0x2080a647` (status `0x56`, not a size reject) is gone too.
  During the `-L`/`-q` enumeration 10 non-fatal
  `rt RM_CONTROL` lines are still logged: `0x2080014b` status `0x57` ×4, `0x20801357` `0x56` ×2,
  `0x208f1105` `0x56`, `0x90e70113` `0x55`, `0x20808546` `0x56` ×2 (object-not-found / not-supported /
  not-ready); the `-q` output is complete and shows no `Invalid Argument`, so these are optional-query status
  responses rather than user-visible failures.
- CUDA on nvdriver with matched 580 userspace (`cudaload`, same binary and settings):

| Arm (`driver_version=580.178.04`, 580 userspace) | read GB/s | copy GB/s | fp32 GFLOPS | P-state / memory clock | Temp max |
|---|---:|---:|---:|---|---:|
| Stock `580.178.04` `[T]` | 610.5 | 511.5 | 15927.6 | P2 / 6500 MHz | 72 °C |
| nvdriver default (`disable_cuda_p2=0`) | **610.6** | **511.2** | **15996.1** | P2 / 6500 MHz in-kernel; P0 / 7000 MHz samples at process edges | 69 °C |
| nvdriver **`disable_cuda_p2=1`** | **658.7** (+7.9 %) | **545.1** (+6.6 %) | 15857.2 | **P0 / 7000 MHz steady** | 72 °C |

  The `disable_cuda_p2=1` arm confirms the opt-in CUDA-limit bypass on TU102: `cudaload read 4 GB` goes from
  610.6 to 658.7 GB/s (+7.9 %) and copy from 511.2 to 545.1 GB/s (+6.6 %), with all steady samples P0/7000 MHz
  and fp32 unchanged at the 220 W cap (214.5–222.9 W, 66–72 °C). All arms stayed <= 72 °C at fan 98–100 %
  and 220 W; no Xid, `BUG:`, `Oops`, `WARNING:` or hung task appeared. Teardown: `rmmod nvidia_rs` 0,
  `fwsec-sb result, status 0 0 0 0`, `booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0`; stock 580.178.04
  modules reloaded, and the guest was left on stock 580 with persistence mode on, power limit 220 W and fan
  98–100 %. Sanitized logs are available on request.

## Limitations

- Read/copy/fp32 `cudaload` measurements only; the full CUDA matrix is a separate follow-up.
- 580.196.07 was not tested.
- The guest ran on stock 580.178.04 modules after teardown; the matched arm covered the default and
  `disable_cuda_p2=1` nvdriver paths only.
