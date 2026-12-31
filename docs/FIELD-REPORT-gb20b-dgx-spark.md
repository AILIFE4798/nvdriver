# Field Report: NVIDIA DGX Spark GB10 (`GB20B`, `10de:2e12`) Cold-Boot Bring-Up

- **Date:** 2026-12-16
- **Hardware:** NVIDIA DGX Spark (`P4242`), GB10 SoC (`GB20B`, PCI `10de:2e12` rev `a1`, subsystem `10de:0000`, `PMC_BOOT_0=0x1bb000a1`, `PMC_BOOT_42=0x1bba1000`, `BAR0=64 MiB` prefetchable, `BAR1=0`, `BAR3=0`, Grace T254 root port `10de:22d1`)
- **Kernel & Arch:** Linux `7.0.0-1019-nvidia` (`aarch64`, `iommu.passthrough=0`, ARM SMMUv3 active, stock `nvidia` blacklisted on cold boot)
- **Firmware:** Shipping R580 `580.173.02` (`/lib/firmware/nvidia/580.173.02/gsp_ga10x.bin`, `75,012,080 B`, SHA-256 `32cb7cf3e77f97e92f6e92135939ccb3ba382748144569c0dfccf3338d43d963`) + extracted `nvidia/gb20b/gsp/bootloader-580.bin` (`213,100 B`, SHA-256 `72116636c0987c556022180367afdb9495239fd69ab73da33b9f1211eaf8261a`) and `nvidia/gb20b/gsp/fmc-580.bin` (`213,448 B`, SHA-256 `a787547876db92f629cdf0e5c3ebfbc2ba1d9ba20cd4daf35abb072f892409f0`)
- **Branch / Head Tested:** `feat/gb20b-spark-window0` @ `c56d8dd` (clean-room MIT; integrates PRs `#1775`, `#1776`, `#1779`, `#1781`, `#1782`, `#1783` plus the 7 real-silicon fixes isolated below)
- **Verdict:** **PASS** (full cold-boot GSP-RM `580.173.02` bring-up, kernel-side RM + `ZERO_FB` coherent sysmem pool, live `nvidia-smi` + `hwmon` telemetry, `nvidia_rs_modeset.ko` load, clean GSP halt + module unload, `XID_DELTA=0`, zero kernel oops/panics, zero SoC resets)

---

## 1. Executive Summary

The session began with a cold boot and no stock `nvidia.ko` loaded. After several driver builds and load attempts in the same session, `c56d8dd` completed GSP-RM initialization in 1,705 ms. The driver set up a 32 MiB internal coherent system-memory pool, linked RUSD, served telemetry, loaded the modeset module and halted GSP on unload. No CUDA workload ran.

The submission retains the GB20B/GB20C FLR guard in both firmware paths, uses checked field writers and shares the heap size between RMARGS and WPR metadata. These changes and the upstream rebase have not run on hardware. The command below records the historical run.

---

## 2. Seven Real-Silicon Findings Isolated and Fixed During Cold-Boot Bring-Up

These changes accumulated during one session. The heap change was the first build to return success from GSP initialization. The run did not independently isolate the effect of each system-info field.

| # | Symptom on Virgin GB20B | Root Cause | Clean-Room Fix (Commit) |
| --- | --- | --- | --- |
| 1 | `insmod` loaded cleanly, but PCI probe silently returned `-ENODEV` (`-19`) | `hardware::PRODUCTS` only listed `0x2e12` with subsystem `10de:21ec`; shipping DGX Spark reports subsystem `10de:0000` | Added generic `0x2e12` (`NVIDIA GB10`, `Route::OpenOnly`) fallback in `src/nvidia/src/hardware.rs` while preserving `10de:21ec` precedence (`4ae7a2e`) |
| 2 | SEC2 `COTv2` succeeded (`error=0`), GSP-FMC ran and halted with `mbox0 = 0xb` | `signature_section_name()` returned `.fwsignature_gb20x` for `GB20B`/`GB20C` (`arch=0x1b, impl=0xb|0xc`); `gsp_ga10x.bin` signs `GB20B` under `.fwsignature_gb20y` (and `GB10B` under `.fwsignature_gb10y`) | Updated `signature_section_name()` in `src/nvidia/src/gpu/gsp_image.rs` (`d967bec`) |
| 3 | GSP-RM booted to `GSP_INIT_DONE` in `282 ms` with `result = 0x1f` (`NV_ERR_INVALID_ARGUMENT`) | `pci_config_mirror_for_family(Gb20y)` returned `(0, 0)` instead of `(0x92000, 0x1000)` | Mapped `GspFirmwareChipFamily::Gb20y` to `(0x09_2000, 0x1000)` in `src/nvidia/src/gpu/ga10x_gsp.rs` (`d88492c`) |
| 4 | Same `GspSystemInfo` pass on BAR0-only GB20B | `bar3` (`gpuPhysInstAddr`, `+0x10`) was `0` because GB20B exposes no PCI BAR3; PRAMIN sits inside BAR0 at `bar0 + 0x700000` (`0x24700000`) | Derived `bar3 = bar0 + 0x700000` when `bar[3] == 0` on `ZERO_FB` Blackwell SoCs in `src/nvidia/kernel/ga10x_gsp.rs` (`d88492c`) |
| 5 | `GSP_INIT_DONE` still returned `0x1f` (`put=0x6f..0x74` in LibOS RM log) | `GSP_SET_SYSTEM_INFO` left `notifyOpSharedSurfacePhysAddr` (`+0x30`), `pcieAtomicsOpMask` (`+0x38`), Grace T254 `clPdbProperties` (`+0x70`) / `Chipset` (`+0x78`), and ARM64 ACPI absent-method defaults (`+0xa0..+0x340`) zeroed, and requested `EnableResizableBar` / `RMDynBar1P2PEnable` with `BAR1 == 0` | Allocated 4 KiB `notify_op` DMA page, wired `pcie_atomics_op_mask` + T254 chipset fields + ARM64 ACPI defaults, and gated BAR1 registry flags on `bar[1] != 0` (`2e7e527`, `49eb610`) |
| 6 | **Root cause of `GSP_INIT_DONE = 0x1f`:** GSP-RM had no sysmem heap | On `ZERO_FB` Blackwell SoCs, GSP-RM requires a host-allocated `133 MiB` (`0x8500000`) coherent sysmem heap passed in `GSP_ARGUMENTS_CACHED` (`RMARGS +0x48` physAddr, `+0x50` size) matching `WPR_META.gsp_fw_heap_size`; `nvdriver` left both `0` and `dma_adapter.c` capped coherent allocations at `64 MiB` | Raised `NV_RS_DMA_MAX_BYTES` to `256 MiB` in `kernel-open/nvidia/dma_adapter.c` and allocated `133 MiB` `zero_fb_heap` into `RMARGS +0x48/+0x50` and `WPR_META` in `src/nvidia/kernel/ga10x_gsp.rs` -> **`GSP_INIT_DONE = 0` PASS** (`8a6650d`) |
| 7 | `GET_GSP_STATIC_INFO` succeeded, then `boot_rm()` failed with `-EIO` | `parse_static_info()` rejected `best == 0` unprotected FB regions with `Error::NotFound`, even when `fb_length == 0` on a `ZERO_FB` SoC | Added `parse_static_info_for_zero_fb()` allowing `fb_length == 0` with zero FB regions on `ZERO_FB` families (`c56d8dd`) |

---

## 3. Live Silicon Evidence (`c56d8dd`)

### 3.1 Module Load Command

```bash
insmod kernel-open/nvidia_rs.ko \
  pci_target=000f:01:00.0 \
  driver_version=580.173.02 \
  gsp_abi=580 \
  ga10x_gsp=1 \
  gsp_primary=0 \
  compat_chardev_major=1 \
  open_trace=1 \
  firmware_provenance=1
```

### 3.2 Kernel `dmesg` Bring-Up & Clean Teardown Excerpts

```text
[ 1729.595017] nvidia_rs 000f:01:00.0: ga10x: ZERO_FB GSP heap allocated (dma, bytes) f0000000 8500000 0 0
[ 1729.595025] nvidia_rs 000f:01:00.0: ga10x: LibOS args, queues (dma, PTEs, entries) fa701000 fa100000 81 3f
[ 1729.595064] nvidia_rs 000f:01:00.0: ga10x: sysinfo (hypervisor, passthru, fhb vid:did, up_aspm_dis) 4 0 10de22d1 0
[ 1731.300673] nvidia_rs 000f:01:00.0: ga10x: GSP-RM up: ms after booter-load, result 6a9 0 0 0
[ 1731.301018] nvidia_rs 000f:01:00.0: ga10x: static info: FB length, heap base, limit, BAR1 root 0 0 0 0
[ 1731.301023] nvidia_rs 000f:01:00.0: ga10x: static info: internal client, device, subdevice, engineCaps[0] c2000005 abcd0080 abcd2080 8080602
[ 1731.301060] nvidia_rs 000f:01:00.0: ga10x: provenance v2 identity (attempt, chip, product, subsystem) 1 1bb 10de2e12 10de0000
[ 1731.301067] nvidia_rs 000f:01:00.0: ga10x: provenance v2 engine report (attempt, caps0, caps1, caps2) 1 8080602 80044 0
[ 1731.304332] nvidia_rs 000f:01:00.0: ga10x: GR0 context buffers: main, PM, patch, FECS event 158000 b000 4000 10000
[ 1731.306585] nvidia_rs 000f:01:00.0: ga10x: heap split: user video memory from, to, kernel-side from, to 1 0 ec000000 ee000000
[ 1731.306596] nvidia_rs 000f:01:00.0: ga10x: ZERO_FB: BAR1 VRAM identity window disabled; using coherent sysmem pool ec000000 2000000 0 0
[ 1731.307876] nvidia_rs 000f:01:00.0: ga10x: GR0 global buffers: bundle CB, pagepool, attribute CB, RTV CB 3000 20000 c30000 80000
[ 1731.308669] nvidia_rs 000f:01:00.0: ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 0 0 3 2
[ 1731.309134] nvidia_rs 000f:01:00.0: ga10x: display instmem: pa, size, rc ec000000 10000 0 0
[ 1731.318121] nvidia_rs 000f:01:00.0: ga10x: CE class DB (stubbed CE mask, status, error), engineCaps[0] 0 0 0 8080602
[ 1731.318496] nvidia_rs 000f:01:00.0: ga10x: events: GSP, DISP_LOW stall vectors 9b b2 0 0
[ 1731.321044] nvidia_rs 000f:01:00.0: ga10x: RUSD buffer linked (DMA address, status, default poll interval ms, 620 shadow) eabff000 0 1f4 1
...
[ 1787.987348] nvidia_rs 000f:01:00.0: ga10x: unload: GSP halted, RISCV_CPUCTL, mailbox 0, 1 1 410 80000000 0
[ 1788.049543] nvidia_rs: open-trace: remove-exit
```

### 3.3 Live `nvidia-smi` & `/sys/class/hwmon` Output (Zero `nvidia.ko` Loaded)

```text
+-----------------------------------------------------------------------------------------+
| NVIDIA-SMI 580.173.02             Driver Version: 580.173.02     CUDA Version: 13.0     |
|   0  NVIDIA GB10                    Off |   0000000F:01:00.0 Off |                  N/A |
| N/A   44C    P8              5W /  N/A  | Not Supported          |      0%      Default |
+-----------------------------------------------------------------------------------------+
GPU 0: NVIDIA GB10 (UUID redacted)
```

- `hwmon3` (`nvdriver`): `temp1_input=43265` (`43.265 C`, `nvdriver live TSENSE`), `in0_input=656` (`656 mV`).
- `nvidia-smi -q`: `Product Name: NVIDIA GB10`, `Product Architecture: Blackwell`, `Performance State: P8`, `Average Power Draw: 4.86 W`, `Instantaneous Power Draw: 5.19 W`, `Graphics/SM Clock: 208 MHz`, `Applications Clocks Graphics: 2418 MHz`.
- `nvidia_rs_modeset.ko`: loaded cleanly (`registered /dev/nvidia-rs-modeset and /dev/nvidia-modeset`, `standalone KAPI, virtual_display=1`).
- `XID_DELTA`: `0` (zero Xids, zero kernel BUG/Oops/Call traces across the entire session).

---

## 4. Known Follow-Up Items Observed

1. **`nvidia_rs_drm.ko` module dependency on Linux 7.0:** `insmod nvidia_rs_drm.ko` directly without first running `modprobe drm_ttm_helper` reports `Unknown symbol drm_fbdev_ttm_driver_fbdev_probe` (expected when bypassing `modprobe` dependency resolution).
2. **ARM64 `check_kernel_module.py` strict gate:** On `aarch64` with `rustc 1.100.0`, `nv-rust.o_binary` builds cleanly with `largest_stack: 880 B` (`<= 1024 B`), zero NEON/FP instructions, zero GOT relocations, and zero unresolved symbols. Two upstream `master` ARM64 gate items remain outside GB20B bring-up:
   - Five unreachable `x18` lines in precompiled `libcore`'s `core::fmt::num::imp::<impl Display for u32>::fmt` (retained only via `PanicInfo` formatting vtable; `#[panic_handler]` executes `brk #0` immediately).
   - Large struct copies lowered to `bl memcpy`/`memset`/`memmove` under `aarch64-unknown-none -C target-feature=-neon` (bound to Linux's exported `memcpy`/`memset`/`memmove`).
3. **Compute / CUDA workload validation (`NOT_RUN`):** This Window 0 session verified full cold-boot GSP-RM bring-up, kernel-side RM setup, `ZERO_FB` coherent sysmem pool, `hwmon`, `nvidia-smi`, `nvidia_rs_modeset.ko` load, and clean GSP teardown. End-to-end CUDA/UVM compute submission on `nvidia_rs.ko` on GB20B was not executed in this window and remains the next validation milestone.
