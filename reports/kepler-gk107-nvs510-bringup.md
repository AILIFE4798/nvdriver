# Kepler GK10x on nvdriver: NVS 510 recognition, VRAM sizing and fail-closed bring-up

Status: **partial hardware bring-up, 2026-12-20.** Target: NVIDIA NVS 510
(`GK107`, `10de:0ffd`, subsystem `103c:0967`) at `0000:07:00.0` on the z420
test host (kernel `7.3.5-arch1-1`). Production Tesla V100 (`10de:1db1`,
`0000:05:00.0`) remained bound to the pre-existing `nvidia_rs.ko` throughout;
the host was not rebooted and no GPU was reset through sysfs.

This is **not** a claim of CUDA, compute, display or `nvidia-smi` support for
Kepler. The 470.256.02 pre-GSP HAL (devinit, MMU/TLB, FIFO/scheduler,
GR/FECS/PMU, firmware route, display) is still unported; the Kepler first-open
path intentionally returns `-EOPNOTSUPP` after recognition and read-only
diagnostics. See [Related work](#related-work).

## Provenance

- **Static / 470 oracle `[A]`** — `analysis/closed-driver-470/KEPLER_FACTS.md`
  and `analysis/closed-driver-470/chip-tuples.json` (82-row 470.256.02 chip
  table, SHA-256 `0f42939527655a68add0f2e22c67463e2d311950f1498e66484e585648e8ebd6`):
  GK104/GK106/GK107 are architecture `0x0e`, implementations `4/6/7`; their
  primary class set is compute `0xa0c0`, graphics `0xa097`, channel `0xa06f`,
  copy `0xa0b5`; V1 page-table geometry is shared with Maxwell1 (40-bit VA,
  2 levels, 8-byte entries); GK107 has no SEC2/ACR.
- **Public source reference `[S]`** — nouveau `nvkm/subdev/fb/ramgf108.c`,
  `ramgf100.c`, `nvkm/subdev/mmu/vmmgk104.c`, and `nvkm/engine/device/base.c`
  in the local `v7.3.5-arch1` source tree. The GF100/GF108 VRAM path reads
  `0x22438` (FBP count), `0x2243c` (FBPA count), `0x22554` (FBPA override
  bitmap; bit set = disabled), then each enabled FBPA's `NV_PFBPA_CSTATUS` at
  `0x11020c + i*0x1000` (MiB in `[16:0]`). It does **not** use GM107's
  `0x21c14` fuse block or the 580-era `0x100ce0`/`0x1183a4` words.
- **Hardware read-only inventory `[O]`** — raw selected words from the NVS 510
  are in [kepler-gk107-nvs510-inventory.json](kepler-gk107-nvs510-inventory.json).

## What changed

- **Explicit 470 admission overlay** (`src/nvidia/src/hardware.rs`):
  `KEPLER_PRODUCTS` (131 GK104/GK106/GK107 PCI IDs and names from the host
  `pci.ids`, sha256 `6537dd81c73e63a39897a50be13ba2b177ba25b3e49c71ac92e667bbda179f39`)
  and `KEPLER_CHIPS` (`(0x0e, 4|6|7)`). The hash-pinned 580.178.04
  `abi/hardware/*` fixtures and generated 1129/1388/113 tables are unchanged.
  `product()`, `pci_admitted()` and `runtime_chip_admitted()` consult the
  Kepler overlay; `device_name()` remains the 580 oracle table.
- **Separate Kepler chip profiles** (`src/nvidia/src/gpu/legacy_hal.rs`,
  `legacy_hal_data.rs`): `ChipId::{Gk104,Gk106,Gk107}`, `KEPLER_PROFILES`
  with the 470 identity/classes and conservative unresolved capability fields.
  `is_pascal()` is now an explicit GP10x match so Kepler cannot fall into
  Pascal GDDR5X, MMU-v2 or fault-interrupt paths. Maxwell/Pascal count and
  11-row pin are unchanged.
- **Kepler VRAM sizing** (`src/nvidia/src/mmu/vram.rs`):
  `VramSizing::Kepler` now implements the GF100/GF108 FBPA sum above. Kepler
  is also gated by `legacy_requires_physical_probe` and exempt from the
  synthetic 16 GiB `<256 MiB` re-promotion, so a failed probe refuses rather
  than fabricating capacity.
- **Fail-closed first open** (`src/nvidia/kernel/adapter_start.rs`):
  `boot_maxwell_pascal_pre_gsp_inner` returns `-95` for Kepler before any
  BAR0 write, PCI bus-master enable, firmware request or Maxwell/Pascal
  ACR/FECS sequence. With `hardware_inventory=1` it performs only read-only
  register reads and logs the computed VRAM size. `firmware_pack.rs`
  explicitly refuses a nonexistent Kepler 580 pack. `rmapi_engine.rs` and
  `rmapi_node.rs` reject Kepler in the Maxwell/Pascal runtime activation
  entry, and `rmapi/gpu.rs`/`rom.rs` keep Kepler out of Maxwell/Pascal GR
  caps and ROM selection.
- **Read-only Kepler inventory** (`src/nvidia/kernel/adapter_start.rs`):
  `hardware_inventory=1` logs identity, PTOP topology/FBPA, candidate memory
  words, timer and Falcon control words.

## Hardware result (NVS 510, `0000:07:00.0`)

The pre-existing `nvidia_rs.ko` served the production V100 and could not be
unloaded. The same tree was therefore built in a throwaway copy as an isolated
test module (`nv_rs_kep_test`, with module/driver/chardev/sysfs names renamed
and duplicate `EXPORT_SYMBOL`s removed so both modules could coexist); the
test copy was deleted after the run. Only `0000:07:00.0` was unbound from
`nouveau` and bound to the test module; `0000:05:00.0` stayed on `nvidia_rs`.

Observed with `pci_target=0000:07:00.0 hardware_inventory=1 bringup=0 runtime_engines=0`:

| Item | Value |
|---|---|
| `PMC_BOOT_0` `0x000000` | `0x0e73d0a2` → arch `0x0e0`, impl `0x7` (GK107) |
| `PMC_BOOT_42` `0x000a00` | `0x0e7a203d` → arch `0x0e`, impl `0x7` |
| `0x0000a8` Maxwell-era word | `0xbad0011f` (unimplemented, as expected) |
| PTOP FBP / FBPA / override `0x22438` / `0x2243c` / `0x22554` | `2` / `2` / `0` |
| `NV_PFBPA_CSTATUS` `0x11020c`, `0x11120c` | `0x400`, `0x400` MiB (2 GiB total) |
| Broadcast `0x10f20c`; beyond-count mirrors `0x11d/e/f20c` | `0x400`; not counted |
| `0x100ce0`, `0x1183a4` | `0xbadf1000`, `0xbadf1100` (unimplemented) |
| First open of `/dev/…-0000:07:00.0` | errno `95` (`EOPNOTSUPP`) |
| Bring-up notes `4c470009` / `4c47000a` | `0x80000000` / `0` → 2048 MiB |

No GPU fault, no D-state task, and kernel taint remained `12292` (unchanged
from before the run: `SMP` + out-of-tree + unsigned; no oops/proprietary
bit). After unbinding the test module and `rmmod`, `0000:07:00.0` was rebound
to the already-loaded `nouveau`; `glstress` completed
`iters=40 bad=0 sum=5477170.500000` on `NVE7`, the four DP connectors
reappeared, and `0000:05:00.0` remained on `nvidia_rs` throughout.

## Repeating the read-only check on another GK10x board

These are the parameters of the NVS 510 run, for a host where no other GPU uses
`nvidia_rs`. Only do this on a GPU that drives no display. Set `BDF` to the Kepler
card: the module claims a GK10x card only when `pci_target` names it and
`hardware_inventory=1` is set. The default `pci_target=*` claims none.

```sh
BDF=0000:01:00.0
make modules
echo "$BDF" | sudo tee /sys/bus/pci/drivers/nouveau/unbind
sudo insmod kernel-open/nvidia_rs.ko pci_target=$BDF hardware_inventory=1 bringup=0 runtime_engines=0
echo "$BDF" | sudo tee /sys/bus/pci/drivers/nvidia_rs/bind   # only if insmod did not bind it
sudo timeout 10 sh -c ": < /dev/nvidia-rs-$BDF"              # expected: Operation not supported
sudo dmesg | tail -n 300                                     # inventory, notes 4c470009/4c47000a
echo "$BDF" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind
sudo rmmod nvidia_rs
echo "$BDF" | sudo tee /sys/bus/pci/drivers/nouveau/bind
```

Notes `4c470009` and `4c47000a` are the low and high 32 bits of the measured size in
bytes; 2 GiB is `0x80000000` / `0`. Both zero means that the sizing was refused.

## Validation notes

- Offline: `sh tools/validate_all.sh --offline` passed on the final tree:
  `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace` (3517 passed, 0 failed), `make modules` +
  `python3 tools/check_kernel_module.py`, kernel-module-gate tests,
  `make -C src/nvidia audit-codegen`, `check_native_codegen.py`, QEMU EDU
  guest and `--iommu` guest runs, and `test_result_gate.py`. Only the
  `--offline` live-control step and optional maintainer oracles were skipped.
- The offline results above are for the 2026-12-20 tree. The branch was rebased on
  2026-12-23; the hardware run was not repeated on the rebased tree.
- Hardware evidence is from the same tree built as the isolated test module
  described above; `nvidia_rs.ko` itself was not reloaded on the shared host.

## Limits / next work

Kepler compute/CUDA, channels/FIFO/scheduler, GR/FECS/PMU/ACR, TLB
invalidation, UVM properties, and display/KMS remain unimplemented. The first
open is a deliberate `-EOPNOTSUPP` gate. Related upstream work: PR #1951
(GK107M VRAM sizing and pre-GSP EVO KMS display); this change focuses on
GK10x admission, GF100/GF108 FBPA sizing, and fail-closed routing without
touching the 580-pinned fixtures.
