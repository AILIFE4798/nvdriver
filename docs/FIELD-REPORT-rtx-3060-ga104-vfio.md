# Field report: GeForce RTX 3060 12 GB (GA104, `10de:2487`) in a VFIO guest, CachyOS kernel 7.3.8 (clang, IBT): GSP-RM `580.196.07`, nvdriver vs stock on the same VM

Status: **observed on physical silicon, 2026-12-14.** All results are on bare `master` `a7f991b7` with no PRs stacked. nvdriver and the stock open kernel module ran one after the other on the same card, in the same disposable VM, with the same userspace and GSP-RM firmware.

`[O]` = observed on this hardware. `[A]` = derived from the NVIDIA open SDK headers (`src/common/sdk/nvidia/inc` of 580.196.07) or from arithmetic, not measured. `F-0x` are local reference numbers for follow-up comments.

Redacted: hostname, user names, local paths, GPU UUID, PDI.

### GPU, PCI ID, VBIOS & VRAM
- GeForce RTX 3060 12 GB with the **GA104** die (`10de:2487`, rev a1, ASUS subsystem `1043:8866`, GPU part number `2487-150-A1`). Most RTX 3060 boards are GA106. This is the GA104 variant.
- VBIOS `94.04.71.00.D1`. InfoROM image `G001.0000.03.03`.
- `PMC_BOOT_0` `b74000a1`.
- BAR0 16 MiB, **BAR1 16 GiB** (Resizable BAR on in firmware), BAR3 32 MiB.
- Host `reset_method`: `flr bus`.

### Test environment
- **Host:** AMD Ryzen 7 9700X, 117 GiB RAM. CachyOS kernel `7.3.8-1-cachyos` built with clang 23.1.5: `CONFIG_X86_KERNEL_IBT=y`, `CONFIG_CALL_PADDING=y`, `CONFIG_MITIGATION_CALL_DEPTH_TRACKING=y`, `CONFIG_MODVERSIONS` off. Boot parameters `amd_iommu=on iommu=pt pcie_acs_override=downstream,multifunction`.
  - The GPU (`01:00.0`) is alone in its IOMMU group. Its HDA function (`01:00.1`, `10de:228b`) is in a separate group and stayed on the host.
  - The host desktop runs on the iGPU. The host never loaded `nouveau` (blacklisted) or `nvidia.ko` for this card.
- **Guest:** `tools/vm/run_vfio_guest.py --rombar-off`. This is the repo's disposable QEMU 11.1.4 / KVM VM: host kernel, host `/usr` over 9p, no other GPU.
  - nvdriver: `--modparams "driver_version=580.196.07"`, plus the runner's `runtime_engines=1 pci_target=<bdf>`.
  - nvdriver reports `ga10x: sysinfo (hypervisor, passthru, ...) 3 1 ...`.
- **nvdriver:** `master` `a7f991b7`, `make modules` against the host's `7.3.8-1-cachyos` headers. `check_kernel_module.py`: `"passed": true`, `largest_stack: 1016`, `ibt_gate_enforced: true`.
  - `nvidia_rs.ko` sha256 `c03f850e3fac0d6beb669d3307f40fdb4b29c13ae0a1e1653ad54c6fa26333ae`, srcversion `9979252CB2B4D6DAD3DEABC`.
  - Toolchain: rustc 1.100.0 (rustup, `rust-toolchain.toml`), host clang 23.1.7.
- **GSP-RM firmware:** `nvidia/580.196.07/gsp_ga10x.bin` from the CachyOS `nvidia-580xx-utils 580.196.07-2` package, sha256 `54fab98e1ceb4778564712c5146d0d9313725c96e46240d909becaafb449031f`. Bootloader and booters are the ones bundled in nvdriver (`gsp_ucode.rs`, Ga10x, 580.196.07).
- **Userspace:** CachyOS `nvidia-580xx-utils 580.196.07-2` (CUDA 13.0).
- **Stock baseline:** NVIDIA open kernel modules 580.196.07, from the CachyOS `nvidia-580xx-open-dkms 580.196.07-2` source package (signature checked), built for the same kernel with `LLVM=1`. `nvidia.ko` sha256 `9e3f5e7bfc6779d678b45114af54df90a1ccd0efba3cd95f52a11c284b55035b`. Not installed on the host. Loaded only inside the guest.
- **Run order (each a fresh VM):** nvdriver smoke, then stock smoke, then nvdriver ioctl capture, then stock ioctl capture.

### Offline gate on this host
- `KERNEL_UNAME=7.3.8-1-cachyos sh tools/validate_all.sh --offline`: 53 PASS, 2 FAIL, 6 SKIP, `tests passed 2799 failed 0`.
- The two FAILs (`guest_iommu`, `result_gate`) are a test-harness race, not a driver failure (F-07 below).

### Milestones reached `[O]`
- [x] Module loads, binds the GPU, and first-open bring-up completes on a card with no GSP boot since power-on.
- [x] GSP-RM 580.196.07 boot through the bundled 580.196.07 Ga10x booters: FWSEC-FRTS result 0, booter-load halted cleanly, `GSP-RM up` about 1.7 s after booter-load.
- [x] BAR1 round trip check passes (`6a102b1a`/`51de0ba1`). BAR1 window is mapped 1:1 over 12 GiB VRAM.
- [x] `nvidia-smi` and `nvidia-smi -q`: name, VBIOS, InfoROM, PCI, temperature, power (`28 W / 170 W`), 12288 MiB.
- [x] `tools/vm/ga10x_cuda_smoke.py`: **7/7 on both drivers**. The tests are `VEC_ADD_D2D_EVENT`, `ATOMIC_SUM`, `PINNED_HOST_ASYNC`, `UVM_MANAGED`, `CUDA_GRAPH`, `CUDA_VMM` and `MULTIPROC_2X`.
- [x] Teardown: FWSEC-SB result 0, booter-unload result 0, WPR2 cleared, `rmmod nvidia_rs` OK.
- [x] Host stayed clean through all four VM runs (`/proc/sys/kernel/tainted` unchanged, no oops).

### Smoke comparison: `nvidia-smi`, the first 60 lines of `nvidia-smi -q`, and CUDA smoke output `[O]`
Only these lines differ (after removing timestamps):

| Item | nvdriver | stock |
|---|---|---|
| `Addressing Mode` | `None` | `HMM` |
| `DEVICE ... vram_mib` (CUDA total memory) | 11900 | 11909 |
| temperature / power / util in the table | 45 C / 28 W / 0 % | 49 C / 43 W / 19 % (card warm from the previous run, not meaningful) |

- **F-01 (known): no HMM.** On nvdriver, `UVM_MM_INITIALIZE` (`0x4b`) returns `rmStatus=0x10006` (`NV_WARN_NOTHING_TO_DO`), and libcuda never issues `UVM_PAGEABLE_MEM_ACCESS_ON_GPU` (UVM ioctl 70), which it does on stock. This matches the existing reports (#436/#1136, the RTX 4090 and GTX 1650 reports).
- **F-02 (known): 9 MiB less CUDA-visible VRAM.** This is the total-memory gap of #1136.

### ioctl transcripts: nvdriver vs stock, same VM `[O]`
- **Method:** `tools/ioctl_capture/nv_ioctl_capture.c` as `LD_PRELOAD` inside the guest, on the same three workloads as `replay_live.sh`: `nvidia-smi -L`, `nvidia-smi`, `tools/ioctl_capture/cuda_basic.py`.
- **Comparison:** `replay_diff.py diff --gold-raw <stock>.jsonl <workload> <ours>.jsonl`.
- **Payload noise:** most payload mismatches are user-space pointers stored in the parameter blocks (`0x7ffd...` heap/stack addresses in `0x101`, `0x80170d`, `0x20801201`). They differ between any two runs and are left out below.

| Workload | stock steps | nvdriver steps | aligned steps | status match (aligned) | unaligned (stock only / nvdriver only) | `roundtrip_match` |
|---|---|---|---|---|---|---|
| `nvidia-smi -L` | 40 | 38 | 38 | 38/38 = 100.0 % | 2 / 0 | n/a |
| `nvidia-smi` | 98 | 105 | 96 | 94/96 = 97.92 % | 2 / 9 | n/a |
| `cuda-basic` | 577 | 576 | 576 | 576/576 = 100.0 % | 1 / 0 | True on both |

The status match rate is `replay_diff.py`'s `status_match_rate_pct`. It counts only steps it could align between the two transcripts. Unaligned steps are listed separately as "missing in ours" / "extra in ours" (F-01, F-05).

**The rate does not cover embedded UVM statuses.** For UVM ioctls (133 of the 576 aligned `cuda-basic` steps) it compares only the ioctl return. The captures have no `rm_status` field: `NV_CAPTURE_UVM_ABI`, which records it, did not exist at `a7f991b7`. The rates therefore do not establish UVM status parity. For example, `UVM_MM_INITIALIZE` counts as a match although its `rmStatus` is `0x10006` on nvdriver and `0` on stock (F-01).

#### F-03: `NV0000_CTRL_CMD_GPU_GET_ID_INFO(_V2)` (`0x202`/`0x205`) sets `BOOT_MASTER`
- `gpuFlags` (offset +4) is `0x00` on stock and `0x08` on nvdriver. Per `[A]` `ctrl0000gpu.h`, that is bit 3, `NV0000_CTRL_GPU_ID_INFO_BOOT_MASTER`.
- The nvdriver log shows `ga10x: ACPI sysinfo: primary=1`.
- The guest has no other VGA device and runs with `--rombar-off`. In that same guest, stock does not report the GPU as boot master. I have not checked how either driver decides this.

#### F-04: InfoROM ECC chain

| Control | stock | nvdriver |
|---|---|---|
| `NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT` (`0x20800157`) | `0x56` `NV_ERR_NOT_SUPPORTED` | **`0` OK** |
| `NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION` (`0x2080014b`) in `nvidia-smi` | 1× `0`, 4× `0x57` | 1× `0`, **5×** `0x57` (the extra one asks for object `"ECC"`) |
| `NV208F_CTRL_CMD_GPU_VERIFY_INFOROM` (`0x208f1105`) | `0` OK, `result=2` (`..._RESULT_VALID`) | **`0x56`** |

- GeForce has no ECC, so stock declines the ECC support query.
- nvdriver answers OK, so NVML goes on to ask for an ECC InfoROM object that does not exist.
- The other `0x2080014b` → `0x57` answers, and `NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT` (`0x20801357`) → `0x56`, are identical on stock. The `rt RM_CONTROL ... status=0x57/0x56` lines in nvdriver's dmesg are therefore mostly expected answers, not errors.

#### F-05: different NVML path in `nvidia-smi`
- **Only on stock:** RM allocations of `AMPERE_SMC_CONFIG_SESSION` (`0xc639`) and `AMPERE_SMC_MONITOR_SESSION` (`0xc640`), both status 0.
  - nvdriver never receives these allocations, so NVML decided not to ask.
- **Only on nvdriver:**
  - `NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2` (`0x20800513`) ×3.
  - `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (`0x20802068`).
  - Non-public power controls `0x2080a637` (96024 B), `0x2080a613`, `0x2080a61f` and `0x2080a097`.
- **Not attributed.** Candidates are F-03, F-04 and F-06. I have not bisected which answer flips NVML's path.

#### F-06: capability and info payloads that differ (first occurrence, `cuda-basic`)

| Control | Field | stock | nvdriver |
|---|---|---|---|
| `NV0000_CTRL_CMD_SYSTEM_GET_FEATURES` (`0x1f0`) | features | `0x08` (`UUID_BASED_MEM_SHARING`) | `0x09` (+ bit 0 `SLI`) |
| `NV0080_CTRL_CMD_FB_GET_CAPS_V2` (`0x801307`) | byte 2 | `0x12` | `0x1a` (+ `0x08`, not named in the 580.196.07 SDK headers) |
| `NV2080_CTRL_CMD_CE_GET_ALL_CAPS` (`0x20802a0a`) | CE2 / CE3 byte 0 | `0xe2` / `0xe2` | `0xe6` (+ `CE_SYSMEM_READ`) / `0xea` (+ `CE_SYSMEM_WRITE`) |
| `NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE` (`0x20801218`) | `totalBufferSize`, all 8 calls | **`0xec9000`** (14.79 MiB) | **`0xb0a000`** (11.04 MiB) |
| `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (`0x800292`) | `numClasses` | 107 | 110 |
| `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX` (`0x13a`) | byte +0x48 | `0x00` | `0x67` |
| `NV2080_CTRL_CMD_FB_GET_INFO_V2` (`0x20801303`) | 3 of the queried values (+0x8, +0x10, ...) | differ | differ (not decoded) |

Class list, set difference:
- **Only on stock:** `0x0f 0xe0 0xf1 0xf3 0xf8 0xf9 0xfb 0xfe 0x503c 0xa081 0xa084`.
- **Only on nvdriver:** `0x72 0x91 0x93 0xc1 0x83df 0x85b6 0x90ec 0x95a1 0xa082 0xb297 0xb6b9 0xc310 0xc572 0xc58b`.

`cuda-basic` still matches stock status for status and the H2D/D2H round trip matches. None of F-03 to F-06 broke the smoke tests. The GR context buffer size (F-06) is the one most likely to matter for VRAM use per context.

### Build and harness observations on a clang/IBT/call-depth-tracking kernel
- **F-07, test-harness race.** `guest_iommu` / `result_gate` fail intermittently. Userspace markers on the guest serial console are split by concurrent kernel `printk` output. Examples:
  - `NV_RS_VM_BATCH_R[    5.886630] NV_RS_VM_BATCH_PARTIAL_FAIL`
  - `NV_RS_VM_PAGE_BA[    3.409797] NV_RS_VM_BATCH_PARTIAL_FAIL`

  `tools/vm/guest_results.py` then counts one marker too few. Each rerun broke a different marker. The guest runs themselves ended with exit 0 and no timeout.
- **F-08, objtool warning.** `nvidia_rs.o: warning: objtool: <mangled Rust symbol>: symbol name too long, can't create __pfx_ symbol`. It appeared twice on 7.3.7 and three times on 7.3.8. Both kernels have `CONFIG_CALL_PADDING=y` and `CONFIG_MITIGATION_CALL_DEPTH_TRACKING=y`. The affected symbols are `core::iter` adapters in `rmapi::providers::class_db::records_for_arch` instantiated with `KernelAlloc`. I have not checked whether a missing `__pfx_` symbol matters at runtime. The module gate still passes.
- **F-09, rustc warning.** With rustc 1.100.0 the build prints: `unknown and unstable feature specified for -Ctarget-feature: harden-sls-ret / harden-sls-ijmp ... will become a hard error in a future release`.

### Run log
This section is a record of the commands that produced the results above, in the order they ran. It is not a hardened reproduction script. Commands run from the nvdriver checkout unless a `cd` says otherwise.

Host state: the GPU is bound to no driver (nouveau blacklisted). `nvidia-580xx-utils 580.196.07` provides userspace and `gsp_ga10x.bin`.

**1. Build nvdriver and the stock modules.** `STOCK_SRC` is the unpacked `usr/src/nvidia-580.196.07` tree of the `nvidia-580xx-open-dkms 580.196.07-2` package.

```sh
make modules KERNEL_UNAME=7.3.8-1-cachyos
(cd "$STOCK_SRC" && make -j16 IGNORE_PREEMPT_RT_PRESENCE=1 NV_EXCLUDE_BUILD_MODULES='' \
  KERNEL_UNAME=7.3.8-1-cachyos LLVM=1 CC=clang LD=ld.lld modules)
mkdir -p target/stock-580-kmods && cp "$STOCK_SRC"/kernel-open/*.ko target/stock-580-kmods/
```

**Which stock module the guest loads:**
- The stock arm of `run_vfio_guest.py` loads `/usr/lib/modules/<kver>/updates/dkms/nvidia.ko` if it exists. Only otherwise does it use `/repo/target/stock-580-kmods/`.
- This host had no `updates/` directory for `7.3.8-1-cachyos`, so the guest loaded the copy above (sha256 in "Test environment").
- The guest log confirms `NVRM: loading NVIDIA UNIX Open Kernel Module for x86_64  580.196.07  Release Build`.
- On a host with a DKMS-installed `nvidia.ko`, check `modinfo -F version` first.

**2. Smoke runs.**

```sh
sudo python3 tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --driver rust --rombar-off \
  --modparams "driver_version=580.196.07" --timeout 300 \
  --cmd 'nvidia-smi; nvidia-smi -q | head -60; python3 /repo/tools/vm/ga10x_cuda_smoke.py'
sudo python3 tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --driver stock --rombar-off --timeout 300 \
  --cmd 'nvidia-smi; nvidia-smi -q | head -60; python3 /repo/tools/vm/ga10x_cuda_smoke.py'
```

`NV_RS_VFIO_RUN_END rc=0` carries only the status of the last command, the CUDA smoke test. The exit status of the two `nvidia-smi` steps was not captured. Both serial logs contain the output of `nvidia-smi` and at most the first 60 lines of `nvidia-smi -q`.

**3. ioctl captures.** The shim is built on the host. The guest wrapper loads it by its absolute guest path.

```sh
mkdir -p target/ioctl-capture
gcc -shared -fPIC -O1 -pthread -o target/ioctl-capture/nv_ioctl_capture.so \
  tools/ioctl_capture/nv_ioctl_capture.c -ldl
```

Guest wrapper `target/ioctl-capture/guest_capture.sh`, as used for the recorded runs. It prints each workload's status and record count but does not turn a failure into a non-zero exit:

```sh
#!/bin/sh
drv=${1:?usage: guest_capture.sh rust|stock}
case "$drv" in rust|stock) ;; *) echo "bad driver tag: $drv"; exit 2 ;; esac
cd /repo || exit 2
dir=/repo/target/ioctl-capture/$drv
mkdir -p "$dir"
shim=/repo/target/ioctl-capture/nv_ioctl_capture.so
run() { # run NAME CMD...
    name=$1; shift
    : > "$dir/$name.jsonl"
    NV_CAPTURE_OUT="$dir/$name.jsonl" LD_PRELOAD="$shim" timeout 120 "$@" \
        > "$dir/$name.stdout" 2> "$dir/$name.stderr"
    rc=$?
    echo "NV_CAPTURE $drv $name exit=$rc records=$(wc -l < "$dir/$name.jsonl")"
}
run nvidia-smi-L nvidia-smi -L
run nvidia-smi nvidia-smi
run cuda-basic python3 tools/ioctl_capture/cuda_basic.py
sync
```

```sh
sudo python3 tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --driver rust --rombar-off \
  --modparams "driver_version=580.196.07" --timeout 300 \
  --cmd 'sh /repo/target/ioctl-capture/guest_capture.sh rust' &&
sudo python3 tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --driver stock --rombar-off --timeout 300 \
  --cmd 'sh /repo/target/ioctl-capture/guest_capture.sh stock'
```

The `NV_CAPTURE` lines were checked by hand. All six workloads exited 0 with non-empty transcripts:
- nvdriver: `nvidia-smi -L` 38 records, `nvidia-smi` 105, `cuda-basic` 576.
- stock: 40, 98 and 577.

`cuda_basic.py` printed `roundtrip_match True` on both drivers.

**With a newer runner:** the recorded runs used `run_vfio_guest.py` at `a7f991b7`, which exported `/repo` writable. The current runner exports it read-only, so this wrapper cannot write its transcripts there. To get new ones out, set `dir=/tmp/ioctl-capture/$drv` in the wrapper (guest tmpfs) and print the files to the serial console, which the runner saves as `serial.log`. Use this as `--cmd`, here for `rust`:

```sh
sh /repo/target/ioctl-capture/guest_capture.sh rust; rc=$?
tar -C /tmp/ioctl-capture/rust -czf /tmp/cap.tgz .
echo "CAP_SHA256 $(sha256sum < /tmp/cap.tgz)"; base64 /tmp/cap.tgz | sed "s/^/CAP /"; (exit $rc)
```

Then unpack on the host. The runner prints its output directory as `run directory: <path>`; under `sudo` only root can read it. The checksum must match the `CAP_SHA256` line in the log, because a kernel message can split a console line:

```sh
RUN_DIR=/path/printed/by/the/runner
sudo cat "$RUN_DIR/serial.log" | tr -d '\r' | sed -n 's/^CAP //p' | base64 -d > cap.tgz && sha256sum < cap.tgz
mkdir -p target/ioctl-capture/rust && tar -C target/ioctl-capture/rust -xzf cap.tgz
```

I checked this encode/decode path on the host with the recorded transcripts and a simulated console log, not in a VM with the current runner.

**4. Comparison**, once per workload (`nvidia-smi-L`, `nvidia-smi`, `cuda-basic`). `replay_diff.py` exits non-zero when it finds divergences, which all three workloads have:

```sh
python3 tools/ioctl_capture/replay_diff.py diff target/ioctl-capture/stock/<workload>.jsonl <workload> \
  target/ioctl-capture/rust/<workload>.jsonl --gold-raw --json-report target/ioctl-capture/diff-<workload>.json
```
