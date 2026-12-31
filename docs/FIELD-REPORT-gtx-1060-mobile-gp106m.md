# Field report: GeForce GTX 1060 Mobile / Max-Q (GP106M, `10de:1c20`, 6 GiB GDDR5), Dell Optimus laptop, Ubuntu 26.04.1 LTS kernel 7.0.0-48-generic

Status: **replacement hardware execution on bare-metal physical silicon, 2026-12-21.**
Primary results below are on **bare `master` (`c06e2d4e`)** and on an A/B cherry-pick of PR `#2104` (`cad3329f`) onto `c06e2d4e` (replacement hardware execution with `nvidia_rs.ko`): module load, PCI/DMA preparation, first-open hardware inventory, `nvidia-smi` (`6144 MiB`, `P8`), `cuInit`, `cuDeviceTotalMem` (`5632 MiB`), and clean unbind/`rmmod` succeed with zero Xid/DMAR/Oops/BUG events. Both runs reach the same observed failure boundary at `cuDevicePrimaryCtxRetain`, which returns `999` (`CUDA_ERROR_UNKNOWN`) following `RM_CONTROL cmd=0xa06c0101 status=0x65` (`4c4700de=00000000`, `4c4700df=00100009`), alongside SEC2 ACR returning `MAILBOX0=0x29` (`4c470006`) and FECS context-size discovery falling back to `0x180000` (`4c470004`). Because these runs do not isolate individual missing components, any causal link between this failure boundary and SEC2 ACR, the open GP106M bring-up PRs (`#1607`, `#1611`, `#1620`, `#1987`), or local LS FECS/GPCCS bring-up changes is an unverified hypothesis rather than a demonstrated root cause.

A clearly separated **Stacked GP106M Bring-Up Reference (NOT `master`)** section at the bottom records what the same physical silicon reaches on a local branch carrying those open PRs plus additional local signed-PMU / LS FECS-GPCCS bring-up changes, purely as unisolated hardware context.

Evidence categories follow `AGENTS.md §1.3` strictly:
- `replacement hardware execution` = observed directly on physical GP106M silicon running `nvidia_rs.ko` (kept strictly separate from stock original-driver `[T]`/`[O]` categories, which are not reported here).
- `[A]` = derived from repository source inspection.
- `[E]` = executed offline (unit tests, codegen/IBT module gate).

Redacted: hostnames, user names, local paths, GPU UUID, serial numbers.

---

## Environment

- **GPU:** 1x NVIDIA GeForce GTX 1060 Mobile / Max-Q (`GP106M`, PCI `10de:1c20`, subsystem `1028:0802`, rev `a1`, VGA class `0x030000`, `PMC_BOOT_0 = 0x136000a1`, `PMC_BOOT_42 = 0x136a1000`), 6 GiB GDDR5.
- **PCIe topology & BARs:**
  - `0000:01:00.0` (IOMMU group 1), parent root bridge `0000:00:01.0`, laptop Optimus configuration (internal display driven by Intel iGPU; dGPU runs headless compute with `nvidia_drm.modeset=0` and stock `nvidia*`/`nouveau` blacklisted).
  - BAR0: `16 MiB` (32-bit, non-prefetchable).
  - BAR1: `256 MiB` (64-bit, prefetchable; non-ReBAR).
  - BAR3: `32 MiB` (64-bit, prefetchable).
  - Expansion ROM: `512 KiB` (`[disabled]`); on cold POST in this Optimus laptop, BAR0 PROM (`0x00300000`) lacks a `0xaa55` VBIOS signature and VBIOS retrieval relies on ACPI `_ROM` (`#1987`).
- **Host / OS:** Dell Inspiron 15 7577 (Intel x86_64), bare metal (no VM), Ubuntu 26.04.1 LTS, kernel `7.0.0-48-generic` (`SMP PREEMPT_DYNAMIC`), `pcie_aspm=off`, pinned `rustc 1.100.0`.
- **Firmware:** `/lib/firmware/nvidia-rs/580.178.04/gp10x.fw` extracted from NVIDIA `580.178.04`.
- **Userspace:** NVIDIA `580.196.07` userspace (`libcuda`, `libnvidia-ml`, `nvidia-smi`).
- **Bare `master` load options (warm-POSTed with PCIe root bridge `0000:00:01.0` held in `D0`):**
  ```sh
  insmod kernel-open/nvidia_rs.ko \
    pci_target=0000:01:00.0 \
    hardware_inventory=1 \
    open_trace=1 \
    runtime_engines=1 \
    pascal_tlb_ack=1 \
    compat_chardev_major=1 \
    driver_version=580.196.07
  ```

---

## Bare `master` (`c06e2d4e`) & PR `#2104` A/B Results (replacement hardware execution / `[E]`)

Full public run notes were recorded on [PR #2104](https://github.com/nvdriver/nvdriver/pull/2104#issuecomment-7927663554) (2026-12-21).

### Offline gate `[E]`

- `make modules` + `tools/check_kernel_module.py`: PASS (`largest_stack: 1016`, `0` GOT relocations, `0` `memcpy`/`memset`/`memmove`, `0` SIMD/x87).
- `gpu::legacy_hal::tests::legacy_start_does_not_push_fecs_halt_pipeline` (on `c06e2d4e` + `cad3329f`): PASS (`1 passed; 0 failed`).

### Bare-metal silicon comparison (replacement hardware execution)

| Check | Control: bare `master` (`c06e2d4e`) | Test: `c06e2d4e` + `#2104` (`cad3329f`) |
|---|---|---|
| Module load & PCI/DMA preparation | PASS | PASS |
| Bring-up notes (`4c470001` / `4c470005` / `4c470003`) | `00000020` / `0000000c` / `00087000` | `00000020` / `0000000c` / `00087000` |
| SEC2 ACR result (`4c470006`) | `00000029` (`MAILBOX0=0x29`) | `00000029` (`MAILBOX0=0x29`) |
| FECS context size fallback (`4c470004`) | `00180000` (fallback) | `00180000` (fallback) |
| `nvidia-smi` | `NVIDIA GeForce GTX 1060 with Max-Q Design`, `6144 MiB`, `P8` (`rc=0`) | Byte-for-byte identical (`rc=0`) |
| `cuInit(0)` / `cuDeviceGetCount` | `rc=0`, `device_count=1` | `rc=0`, `device_count=1` |
| `cuDeviceTotalMem` | `5632 MiB` (`6144 - 512 MiB` default reserve) | `5632 MiB` |
| `cuDevicePrimaryCtxRetain` | `999` (`CUDA_ERROR_UNKNOWN`) | `999` (`CUDA_ERROR_UNKNOWN`) |
| Runtime control failure (`open_trace`) | `4c4700de=00000000`, `4c4700df=00100009`, `RM_CONTROL cmd=0xa06c0101 status=0x65` | Byte-for-byte identical |
| Clean PCI unbind + `rmmod` | PASS (`rc=0`), 0 Xid/DMAR/Oops/BUG/`retirement failed` | PASS (`rc=0`), 0 Xid/DMAR/Oops/BUG/`retirement failed` |

### Key bare-metal hardware inventory observations (replacement hardware execution)

From first-open `hardware_inventory=1` on `0000:01:00.0`:
- `0x000000` (`NV_PMC_BOOT_0`): `0x136000a1`
- `0x000a00` (`NV_PMC_BOOT_42`): `0x136a1000`
- `0x088000` (`NV_XVE_ID`): `0x1c2010de`
- `0x088008` (`NV_XVE_REV_ID`): `0x030000a1`
- `0x022700..0x022718` (`NV_PTOP_DEVICE_INFO`): `0x8006183e`, `0x80000003`, `0x00400005`, `0x9c028c3e`, `0x8000004f`, `0x001040ad`, `0xa0030e3e`

### Scope note on `#2104` (replacement hardware execution / `[A]`)

On both bare `master` and `master` + `#2104`, SEC2 ACR returned `MAILBOX0=0x29` (`4c470006`) and FECS context-size discovery fell back to `0x180000` (`4c470004=00180000`), so live LS FECS/GPCCS bring-up was not reached on bare `master` and the hardware FECS-boot path exercised by `#2104` was not isolated in this A/B run (same caveat noted for GM107).

---

## Remaining Upstream PR Gap Between Bare `master` and Full GP106M Compute `[A]`

Pieces from GP106M bring-up are split into small single-topic PRs against `master`:

| Status | PR | Scope |
|---|---|---|
| Merged | [#1606](https://github.com/nvdriver/nvdriver/pull/1606) | Flush x86 CPU cache lines in `sync_range` for Falcon No-Snoop DMA |
| Merged | [#1618](https://github.com/nvdriver/nvdriver/pull/1618) | Stock 580 pre-Turing Z/S PTE kinds for depth surfaces |
| Merged | [#1619](https://github.com/nvdriver/nvdriver/pull/1619) | Pascal compute MMIO DMA mappings (stock `_nv041217rm`) |
| Merged | [#1988](https://github.com/nvdriver/nvdriver/pull/1988) | Pascal GP10x golden-context programming and tile-map tables |
| Merged | [#2186](https://github.com/nvdriver/nvdriver/pull/2186) | Allow shared GR0 RC reset when physically stuck on faulting context |
| Open | [#1987](https://github.com/nvdriver/nvdriver/pull/1987) | ACPI `_ROM` fallback when Optimus BAR0 PROM lacks `0xaa55` VBIOS signature |
| Open | [#1607](https://github.com/nvdriver/nvdriver/pull/1607) | Pascal pre-Volta RAMFC, CCSR runlist bind, and GP106 PTOP CE routing |
| Open | [#1611](https://github.com/nvdriver/nvdriver/pull/1611) | Register cold PCI IRQ, arm PGRAPH servicer, and drain PFIFO rollups |
| Open | [#1620](https://github.com/nvdriver/nvdriver/pull/1620) | Unblock RM-managed graphics TSG joins and bind shared GR context |

---

## Stacked GP106M Bring-Up Reference (NOT bare `master`, replacement hardware execution)

On a separate local development branch stacking the four open PRs above (`#1607`, `#1611`, `#1620`, `#1987`) together with local GP106M signed-PMU / LS FECS-GPCCS bring-up on this same physical laptop (`0000:01:00.0`, `10de:1c20`, kernel `7.0.0-48-generic`), the following behaviors were observed live on silicon:

- **LS FECS/GPCCS boot:** discovers exact hardware FECS context size `4c470004=00087500` (and runs full CUDA contexts + H2D/D2H cleanly without pushing `0x04` after `0x10`, matching `#2104`).
- **Live `hwmon` (`/sys/bus/pci/devices/0000:01:00.0/hwmon/hwmon*`, idle snapshot):**
  - `name=nvdriver`
  - `temp1_input=56000` (`56.0 C`, `temp1_label=nvdriver live TSENSE`)
  - `in0_input=925` (`925 mV`)
  - `gpc_clock_mhz=607`, `mem_clock_mhz=4004`, `pstate=P8`
  - `power1_average=23801000` (`23.801 W`), `power1_cap=300000000` (`300 W` default placeholder cap)
  - `gpu_util_pct=0`, `mem_util_pct=0`
  - `temp1_max`, `temp1_crit`, `temp2_input` (`hotspot`), `temp3_input` (`mem`): `-ENODATA`
- **Sustained CUDA compute & S3 resume:** runs multi-process CUDA workloads (including local `libllama` / Ollama inference on `CUDA0`) and physical S3 `rtcwake` suspend/resume cycles cleanly without PCIe `MalfTLP`/AER errors.

These stacked-branch observations are recorded strictly for hardware context and are **not** claimed for bare `master`.
