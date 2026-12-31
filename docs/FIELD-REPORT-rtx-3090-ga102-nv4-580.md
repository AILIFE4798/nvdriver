# Field report: 2× GeForce RTX 3090 (GA102, NV4), Linux 7.3.8: bare-metal `580.178.04` GSP-RM bring-up, CUDA smoke, and GA102/NV4 peer-path result

Status: **observed on physical silicon, 2026-12-22.** Tested `master` `2cef8910ff05d82c671f9ec2a82ccf5faff56442` (bare `master`, no stacked PRs), with `580.178.04` GSP firmware and staged `580.178.04` userspace. Both GA102s on one host with the NV4 bridge attached; the whole machine booted on `nvidia_rs` with the stock `nvidia` modules blacklisted.

- **Bring-up (P1):** both RTX 3090s bind to `nvidia_rs` on a bare-metal boot, GSP-RM `580` comes up on both (`GSP-RM up` at kernel timestamps `31.399 s` / `33.327 s`, result `0`), `nvidia-smi` enumerates both (`580.178.04`, `24576 MiB`, BDF `0B` / `0C`), and the in-tree CUDA smoke suite passes (`GA10X_CUDA_SMOKE_PASS`: vec-add + async D2D, global atomics, pinned host async, UVM managed, CUDA graph, CUDA VMM, two-process concurrent compute; `sm_86`, `vram_mib=24091`). No NVIDIA Xid, Oops, `Call Trace`, or NVRM error in `dmesg`.
- **Peer path (P2):** with the NV4 bridge physically attached, `can_access_peer` is `0` both ways and all P2P attributes (`perfrank`, `access`, `atomics`) are `0`. Peer copies run at **6.27–6.34 GB/s both directions** — about half the same run's `13.47` / `13.56 GB/s` H2D/D2H controls, i.e. host-staged — against the same pair's stock NV4 baseline of **52.8 / 44–48 GB/s**. D2D control `396.7` / `418.8 GB/s`; every peer row `VERIFY_OK`. **P2P capability is off, not a slower NVLink.**
- **Open:** the cause split is open — the boot used a translating IOMMU (`iommu: Default domain type: Translated`) and the in-tree NVLink bring-up is GV100-keyed. A candidate next test is the same boot with `iommu=pt` plus an NVLink-reporting check. Not covered here: display/KMS modules, suspend, PyTorch/NCCL, load/thermal soak, repeat runs.

## Reproducibility & PR Stack Scope

Tested on bare `master` `2cef8910ff05d82c671f9ec2a82ccf5faff56442`; no PRs were stacked. Upstream `master` has since advanced (`f4e71a4a`, 2026-12-22), so these results were **not** re-run on the newer tip. The host was booted into a dedicated entry with `nvdriver.whole=1 rd.driver.blacklist=nvidia,nvidia-modeset,nvidia-drm,nvidia-uvm module_blacklist=nvidia,nvidia_uvm,nvidia_modeset,nvidia_drm`, so no stock `nvidia` module bound either GPU; the desktop ran on `simpledrm` (no `nvidia-drm`), and a plain reboot returned the stock `620.85.02` session.

Tags: `[O]` observed on physical hardware, `[A]` read from the tree. Host identifiers are redacted (hostname, user name, local paths, disk UUIDs, GPU UUIDs).

![2× RTX 3090 GA102/NV4 stock vs nvdriver peer path](assets/rtx3090-ga102-nv4-580-peer.svg)

---

## Environment `[O]`

| Item | Value |
|---|---|
| GPUs | 2× `NVIDIA GeForce RTX 3090` (GA102), `10de:2204`, 24576 MiB each, VBIOS `94.02.42.C0.06` (test card `0b`); `0000:0b:00.0` (headless) + `0000:0c:00.0` (display) |
| Link / bus | NV4 bridge attached — observed under the stock `620.85.02` reference: `nvidia-smi topo -m` reports NV4, `nvidia-smi nvlink -s` shows 4 links at 14.062 GB/s per GPU (56.248 GB/s unidirectional ceiling); NVLink training/reporting under `nvidia_rs` was not established (see §3). PCIe Gen4 x8 current / Gen4 x16 max on both cards; BAR1 32 GiB on `0b` (ReBAR enabled in firmware) |
| Host CPU | AMD Ryzen 9 5950X |
| OS / kernel | EndeavourOS (Arch) with CachyOS repos; Linux `7.3.8-1-cachyos` |
| IOMMU | AMD-Vi (`ivhd0`), enabled; GPU functions in isolated groups 28 (`0b`) / 29 (`0c`); boot logged `iommu: Default domain type: Translated` |
| Stock reference | NVIDIA open kernel modules `620.85.02` (same rig, measured 2026-12-12 on kernel `7.3.7-2-cachyos` and re-measured 2026-12-13 on `7.3.8-1-cachyos`) |
| `nvidia_rs` build | `master` `2cef8910ff05d82c671f9ec2a82ccf5faff56442`; `nvidia_rs.ko` sha256 `9ab23e0ac07f7e2d7d1f97de395d62b02a99a01306356299438ee3b16046cf1c`; offline gate (`make check`, `make modules`, `tools/check_kernel_module.py`) passed on 2026-12-21 |
| Module parameters | `pci_target=0000:0b:00.0,0000:0c:00.0` passed explicitly — the module default is `*`; `runtime_engines=1` (default); `force_p2p`, `dyn_bar1_p2p`, `enable_resizable_bar` left at defaults |
| Firmware / userspace | `580.178.04` (`gsp_ga10x.bin` + SHA-matched `libcuda`/`libnvidia-ml`/`nvidia-smi`) |

---

## Methodology `[O]`

1. Boot the dedicated whole-machine entry above. No `vfio-pci`, no unbind, no stock `nvidia` module loaded (`lsmod` clean before `insmod`); both GPUs are host-POSTed by firmware.
2. After login, from the lab boot:
   ```sh
   insmod nvidia_rs.ko pci_target=0000:0b:00.0,0000:0c:00.0 runtime_engines=1
   tools/bind_dev_nodes.sh --bind
   ```
   The `pci_target` list is passed explicitly (the module default is `*`). The first client open is what arms the runtime engines and boots GSP-RM.
3. With the staged `580.178.04` userspace on `LD_LIBRARY_PATH`:
   - `nvidia-smi -L` and `nvidia-smi --query-gpu=index,name,driver_version,memory.total,pci.bus_id` (first open);
   - `python3 tools/vm/ga10x_cuda_smoke.py` (CUDA driver-API smoke, PTX JIT, exit 0);
   - a standalone `sm_86` peer benchmark (`cudaMemcpyPeerAsync` and synchronous `cudaMemcpyPeer`, both directions, D2D/H2D/D2H controls, word-verified at both ends; 20 async / 10 sync iterations per size).
4. Capture `dmesg` after the run; restore by a plain reboot to stock `620.85.02`.

The stock baseline on the same pair used the same harness (2026-12-12, stock `620.85.02`, kernel `7.3.7-2-cachyos`; repeated 2026-12-13 on `7.3.8-1-cachyos`). The two arms necessarily use different userspace (`620.85.02` on stock vs `580.178.04` on `nvidia_rs`, the pairing `master` supports on GA102); the same-run H2D/D2H controls are the host-staged reference for the nvdriver arm.

---

## Results

### 1. Bring-up, enumeration, CUDA smoke `[O]`

`insmod` exit 0; `tools/bind_dev_nodes.sh --bind` exit 0; `/dev/nvidia0` (`0b`), `/dev/nvidia1` (`0c`), `/dev/nvidiactl`, `/dev/nvidia-uvm` and the per-GPU `/dev/nvidia-rs-*` nodes present.

Key `dmesg` lines (both GPUs):

```text
nvidia_rs 0000:0b:00.0: Rust PCI/DMA preparation complete; runtime engines armed for first open
nvidia_rs 0000:0c:00.0: Rust PCI/DMA preparation complete; runtime engines armed for first open
nvidia_rs 0000:0b:00.0: ga10x: GSP-RM 580 (gsp_abi is for gsp_bringup's path, not this one; driver_version picks 580.178.04 or 580.196.07) 0 0 0 0
nvidia_rs 0000:0b:00.0: ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
nvidia_rs 0000:0b:00.0: ga10x: GSP-RM up: ms after booter-load, result 66c 0 0 0
nvidia_rs 0000:0c:00.0: ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
nvidia_rs 0000:0c:00.0: ga10x: GSP-RM up: ms after booter-load, result 63c 0 0 0
```

GSP-RM up at kernel timestamps `31.399 s` (`0b`) and `33.327 s` (`0c`); `insmod` was at `28.340 s`. There is no `Xid`, `BUG`, `Call Trace`, NVRM error, or `nvidia_rs` failure line in the post-run `dmesg` (the only `XID` string is the RTL8125B NIC's `XID 641`). The two `ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 5ffe000 5ffee00` lines are the success path: `fwsec_frts` logs them with `self.note`, checks `error == 0` and the WPR2 address against the FRTS layout, then `GSP-RM up` follows `[A]`.

`nvidia-smi`:

```text
GPU 0: NVIDIA GeForce RTX 3090 (UUID: <redacted>)
GPU 1: NVIDIA GeForce RTX 3090 (UUID: <redacted>)
index, name, driver_version, memory.total [MiB], pci.bus_id
0, NVIDIA GeForce RTX 3090, 580.178.04, 24576 MiB, 00000000:0B:00.0
1, NVIDIA GeForce RTX 3090, 580.178.04, 24576 MiB, 00000000:0C:00.0
```

CUDA smoke (`tools/vm/ga10x_cuda_smoke.py`, exit 0):

```text
DEVICE: NVIDIA GeForce RTX 3090 sm_86 vram_mib=24091
VEC_ADD_D2D_EVENT: OK elapsed_ms=0.025
ATOMIC_SUM: OK count=16384
PINNED_HOST_ASYNC: OK
UVM_MANAGED: OK count=1024
CUDA_GRAPH: OK count=2048
CUDA_VMM: OK gran_kib=2048
MULTIPROC_2X: OK [(1, 'OK'), (2, 'OK')]
GA10X_CUDA_SMOKE_PASS
```

### 2. Peer benchmark — `nvidia_rs` `580.178.04` vs stock `620.85.02` `[O]`

`0→1` is `0000:0b:00` (headless) → `0000:0c:00` (display); `1→0` is the reverse. Values in GB/s; every peer row ended `VERIFY_OK`.

| Path | Size | `nvidia_rs` 0→1 | `nvidia_rs` 1→0 | stock 0→1 (run 1 / 2) | stock 1→0 (run 1 / 2) |
|---|---|---:|---:|---:|---:|
| `can_access_peer` / P2P attrs (perfrank, access, atomics) | — | `0` / `0, 0, 0` | `0` / `0, 0, 0` | `1` / `0, 1, 1` | `1` / `0, 1, 1` |
| `cudaMemcpyPeerAsync` | 64 MiB | 6.270 | 6.280 | 52.259 / 52.274 | 47.293 / 43.089 |
| `cudaMemcpyPeerAsync` | 256 MiB | 6.300 | 6.305 | 52.681 / 52.680 | 44.468 / 43.468 |
| `cudaMemcpyPeerAsync` | 1024 MiB | 6.332 | 6.334 | 52.771 / 52.765 | 48.160 / 44.266 |
| `cudaMemcpyPeer` (sync) | 256 MiB | 6.326 | 6.344 | 52.552 / 52.571 | 45.489 / 43.447 |
| `cudaMemcpyPeer` (sync) | 1024 MiB | 6.296 | 6.300 | 52.722 / 52.113 | 44.051 / 43.939 |

Controls on device 0 in the same runs:

| Control | Size | `nvidia_rs` | stock (run 1 / 2) |
|---|---|---:|---:|
| D2D | 256 MiB | 396.710 | — |
| D2D | 1024 MiB | 418.827 | 368.549 / 349.386 |
| H2D | 256 MiB | 13.469 | — |
| H2D | 1024 MiB | 13.470 | 12.240 / 12.113 |
| D2H | 256 MiB | 13.553 | — |
| D2H | 1024 MiB | 13.555 | 11.869 / 11.885 |

The stock baseline was re-measured on kernel `7.3.8-1-cachyos` on 2026-12-13: `0→1` `50.5–52.8 GB/s`, `1→0` `42.0–44.4 GB/s`, every row `VERIFY_OK`; the direction asymmetry (`0b→0c` faster) reproduces.

### 3. Reading the result `[O]` / `[A]`

- **Capability off, not merely slow.** The nvdriver peer copies (`~6.3 GB/s`) are about half the H2D/D2H controls (`13.47` / `13.56 GB/s`), consistent with host-staged transfers; the stock NV4 baseline on the same bridge is `52.8` / `44–48 GB/s`. `can_access_peer` is `0` both ways and the P2P attributes are zero.
- **Where the zero comes from `[A]`:** in `p2p_get_caps_v2` (`src/nvidia/src/rmapi/client.rs`) a multi-GPU row reports all-zero caps unless every pair has reciprocal active NVLink (`has_reciprocal_nvlink`, via `nvlink_mask_between`) or `pcie_p2p_allowed`. The kernel `GpuTable::pcie_p2p_allowed_pair` (`src/nvidia/src/rmapi/system.rs`) requires `force_p2p` (module param default `0x11`, `kernel-open/nvidia/rmapi_node.c`) **and** neither GPU behind a translating IOMMU (`translating_iommu`, set from `nv_rs_dev_has_translating_iommu` in `kernel-open/nvidia/rmapi_node.c`, which tests `iommu_get_domain_for_dev(dev)->type != IOMMU_DOMAIN_IDENTITY`). This boot logged `iommu: Default domain type: Translated` behind AMD-Vi, and none of `force_p2p`, `dyn_bar1_p2p`, `enable_resizable_bar` were overridden.
- **The NVLink half is also open `[A]`:** no NVLink training/active-link log appeared in `dmesg`; the explicit runtime bring-up (`runtime_nvlink_boot` in `src/nvidia/kernel/pmu_bringup.rs`) is gated on `nvlink_gv100::has_nvlink_ioctrl`. Whether GA102 NVLink is trained/reported on this path is therefore not established by this run.
- **Not a defect claim.** This is single-run field evidence on default parameters apart from the explicit `pci_target` override. The candidate next split is the same whole-machine boot with `iommu=pt` (identity domain) plus an NVLink-reporting check, to separate the translating-IOMMU half from the NVLink half.

---

## Caveats & not covered

- **Single run**, one boot, `pci_target` passed explicitly (module default `*`), all other module parameters default; no repeat runs / variance analysis.
- **No display/KMS:** no `nvidia_rs_modeset`/`nvidia_rs_drm`; the desktop stayed on `simpledrm`. Both GPUs, including the display GPU `0c`, were on `nvidia_rs` in this dedicated boot (it was not driving a compositor). Display and display-resume parity are not tested.
- **No suspend/resume** test; no RTD3.
- **No PyTorch, NCCL, Ollama or sustained CUDA load**; the smoke is the in-tree `tools/vm/ga10x_cuda_smoke.py`, not the CUDA Parity Suite.
- **Different userspace across arms:** stock reference `620.85.02` vs `nvidia_rs` `580.178.04` (the pairing `master` supports on GA102). The within-run H2D/D2H controls are the like-for-like host path.
- The **NV4 link mask / P2P capability** result above is specific to the translating-IOMMU boot and the parameters above (`pci_target` override, all others default); it does not establish that GA102/NV4 works or fails with `iommu=pt` or a trained link.

---

## Raw evidence

Retained on the test host (host identifiers redacted when sharing): `run.log`, `dmesg.log`, `dmesg-after.log`, `nvidia-smi.txt`, `nvidia-smi-query.txt`, `cuda-smoke.txt`, `peer-bench.txt`; redacted excerpts available on request.

## References

- [#401](https://github.com/nvdriver/nvdriver/issues/401) — paired stock-vs-nvdriver comparison thread; the same pair's stock GA102/NV4 baseline was posted there on 2026-12-12.
- [#1616](https://github.com/nvdriver/nvdriver/issues/1616) — validation matrix; Level 0 for this card on the same SHA was reported there on 2026-12-21, and this run is the bring-up/CUDA-smoke follow-up for that row (deviations from the matrix script stated there).
- [#1074](https://github.com/nvdriver/nvdriver/issues/1074) — 2× RTX 3090 enumeration hang (mispaired 595 userspace on 580 firmware); this run is the requested matched-`580.178.04` retest on current `master`.
- [#1367](https://github.com/nvdriver/nvdriver/pull/1367), [#522](https://github.com/nvdriver/nvdriver/issues/522) — GSP-route P2P peer establishment and UVM peer-allocation threads (background for the capability-off result).
- [#383](https://github.com/nvdriver/nvdriver/pull/383), [#1305](https://github.com/nvdriver/nvdriver/pull/1305), [#1422](https://github.com/nvdriver/nvdriver/pull/1422) — existing GA102 desktop/display notes and the merged docs-only field-report shape this follows.
