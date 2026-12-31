# Field report: RTX 500 Ada Generation Laptop GPU (AD107GLM, 4 GiB) in VFIO guests, Ubuntu 24.04, Debian 12 and 13, Fedora 45 and Arch: build, load and CUDA on five distros, GSP-RM `580.196.07`

Status: **observed on physical silicon, 2026-12-16**, on bare `master` `db694c11` ("ga10x/gsp: print the stock NVRM: Xid line for GSP-RM Xids (#1536)") with no PRs stacked. One run per distro. There is no stock-driver baseline in this report; the Ubuntu 24.04 guest is the reference for the others.

`[O]` = observed on this hardware. `[T]` = same GPU, repeated measurement, noise level only.

Redacted: hostnames, user names, LAN addresses, local paths, GPU UUID, serial numbers. No firmware contents are included, only file names and the extraction command.

### Test environment `[O]`
- Hardware: Intel Core Ultra 5 135H laptop host, NVIDIA RTX 500 Ada Generation Laptop GPU (AD107GLM, 4 GiB) passed through with VFIO to one QEMU/KVM guest at a time (q35, OVMF, 8 vCPU, 8 GiB). The same GPU as in [FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md).
- Source: `master` `db694c11`. Rust `1.100.0` (from `rust-toolchain.toml`) in every guest. Kernel headers of the running kernel.
- Userspace: NVIDIA `580.196.07` from the `.run` with `--no-kernel-modules --no-dkms`, the same file in every guest.
- Images: official cloud images (Debian 12 and 13 genericcloud, Fedora Cloud Base 45, the Arch cloud image after `pacman -Syu` and a reboot), plus an Ubuntu 24.04 guest as the baseline.
- Module: `tools/dev_reload.sh <ko> uvm_sysfs_compat=1 runtime_engines=1`, version `0.3.2` everywhere. `srcversion` `3DCC8D20481D97BD3825F24` on Ubuntu, Debian 12 and Debian 13 (gcc 12 to 14); `DA8D6068D1FEBAA600D4672` on Fedora and Arch (gcc 16.2.1, kernel 7.x).

### Commands `[O]`
Two files are not in a plain checkout of this `master`; get them from the repository root first.
- `native_hello.ptx` is written by `write_ptx` in `tools/ada_single_gpu_trial.sh`. This extracts the PTX from that function:
  ```sh
  sed -n '/^write_ptx() {/,/^EOF$/{/^write_ptx() {$/d;/^    cat > /d;/^EOF$/d;p}' tools/ada_single_gpu_trial.sh > native_hello.ptx
  ```
- `driver_bench.py` comes from #1644 and imports several other files under `tools/` from that PR. Until it is merged, run it from a separate worktree of the PR; it does not need the module sources of that worktree:
  ```sh
  git fetch origin pull/1644/head && git worktree add ../nvdriver-bench FETCH_HEAD
  ```

The commands below run from the repository root; the benchmark is called from that worktree as `../nvdriver-bench/tools/driver_bench.py`.

```sh
make modules -j8
python3 tools/check_kernel_module.py
sh tools/test_kernel_unit.sh
sudo NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh kernel-open/nvidia_rs.ko uvm_sysfs_compat=1 runtime_engines=1
nvidia-smi
cc -O2 tools/cuda_parity_suite.c -ldl -o suite && ./suite native_hello.ptx 0000:01:00.0
python3 ../nvdriver-bench/tools/driver_bench.py run --quick --pci-bdf 0000:01:00.0 --expect-module nvidia_rs --out driver-bench-quick.json
python3 ../nvdriver-bench/tools/driver_bench.py run --only llm --llm --pci-bdf 0000:01:00.0 --expect-module nvidia_rs --out driver-bench-llm.json
```

The reload passes no `driver_version`, so the module picks the GSP-RM release itself. It picks `580.196.07` only when no `580.178.04` GSP-RM image is installed; with both installed it boots `580.178.04`. On a host that has both, add `driver_version=580.196.07` to the `dev_reload.sh` line to match this report.

### Matrix `[O]`
Exit code, with the seconds in parentheses.

| Distro | Kernel | gcc | build | module gate | unit tests | load | nvidia-smi | CUDA parity | bench quick | LLM pp512 / tg128 (t/s) |
|---|---|---|---|---|---|---|---|---|---|---|
| Ubuntu 24.04 (baseline) | 6.8.0-155-generic | 13.3.0 | 0 (66) | 0 (21) | **1** (0) | 0 (4) | 0 | pass | 0 (8) | 6210 / 105 |
| Debian 12 | 6.1.0-58-cloud-amd64 | 12.2.0 | 0 (56) | 0 (14) | **1** (0) | 0* (1) | 0 | pass | 0 (6) | not run (finding 5) |
| Debian 13 | 6.12.121+deb13-cloud-amd64 | 14.2.0 | 0 (63) | 0 (20) | **1** (0) | 0* (1) | 0 | pass | 0 (7) | 6220 / 105 |
| Fedora 45 | 7.2.11-300.fc45.x86_64 | 16.2.1 | 0 (57) | 0 (12) | **1** (0) | 0* (2) | 0 | pass | 0 (6) | 6230 / 105 (after `openssl3-libs`, finding 6) |
| Arch (rolling, 2026-12-16) | 7.3.8-arch1-1 | 16.2.1 | 0 (55) | 0 (11) | **1** (0) | 0* (2) | 0 | pass | 0 (7) | 6200 / 105 |

`*` `dev_reload.sh` returned 4 until the device nodes existed (finding 2); the load itself worked.

### Findings
1. `[O]` **`sh tools/test_kernel_unit.sh` fails to compile on every distro, Ubuntu included**, before any test runs: `tests/kernel-unit/ffi.c:444:29: error: redefinition of 'nv_rs_pci_gpu_id'` (first defined at `ffi.c:137`). It was a repository bug at this `master`, not a distro difference; fixed in `master` by #1772 (`0e631d9d`). The CI gap remains: no workflow runs `tools/test_kernel_unit.sh`, and nothing in CI runs `tools/validate_all.sh` (the only script that calls it) either. `build.yml` line 6 says the gate runs `make check`, `make modules` and the offline python tests, not `tools/validate_all.sh`. A recurrence would again only show up when someone runs the script by hand.
2. `[O]` **`tools/dev_reload.sh` exits 4 on a fresh guest** without the udev rule: the module loads (`srcversion` matches the built `.ko`) but `/dev/nvidiactl` and `/dev/nvidia0` do not exist, and the script prints `FAIL: nvidia-smi -L failed because device nodes are missing`. It also says this is not a GSP-RM wedge. `./install.sh` installs the udev rule, the `char-major-195-*` alias and `nvdriver-devnodes.service`; without it run `sudo bash tools/bind_dev_nodes.sh --bind` once per load. After that `nvidia-smi -L` lists the GPU and the rest of the run works. All four fresh guests behaved the same; the Ubuntu guest already had the rule and returned 0. Outcome of the review: no auto-bind in `dev_reload.sh` and no behaviour change; the next-step hint, including the `bind_dev_nodes.sh --bind` command, is already printed by `tools/dev_health.sh` (lines 70-79, #1594, in the base `db694c11`).
3. `[O]` **The cloud images have no GSP boot firmware.** nvidia_rs requests `nvidia/ad102/gsp/{bootloader,booter_load,booter_unload,scrubber}-580.bin` and `gsp_ga10x.bin`; on Debian 12 the first load failed on the missing `booter_load-580.bin`. The files must come from the NVIDIA `.run` that matches the userspace, see [INSTALL.md](INSTALL.md) and the extraction command in [FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md):
   ```sh
   sh NVIDIA-Linux-x86_64-580.196.07.run --extract-only --target <pkg>
   python3 tools/extract_gsp_boot_ucode.py \
       --rm-object <pkg>/kernel-open/nvidia/nv-kernel.o_binary \
       --chip ad102 --out-dir <dir>
   sudo install -D -m 0644 <dir>/ad102/gsp/*.bin -t /lib/firmware/nvidia/ad102/gsp/
   sudo install -D -m 0644 <pkg>/firmware/gsp_ga10x.bin -t /lib/firmware/nvidia/580.196.07/
   ```
   In this test the firmware files already present on the Ubuntu guest were copied into `/lib/firmware/nvidia` of the other four guests. Firmware is not part of the repository or of this report.
4. `[O]` **Fedora 45: the NVIDIA `.run` does not self-extract**: `Error : incorrect library version (expecting : 1.5.7 ; actual : 1.6.0)`, the zstd binary and libzstd of the distro do not match. Workaround: `sh NVIDIA-Linux-x86_64-580.196.07.run --extract-decompress` (uses the zstd bundled in the `.run`), then `./nvidia-installer --silent --no-kernel-modules ...` from the extracted directory. Unrelated to the module.
5. `[O]` **Debian 12 cannot run the prebuilt llama.cpp `llama-bench`** that the LLM benchmark downloads: `libc.so.6: version 'GLIBC_2.38' not found` (Debian 12 has glibc 2.36). The LLM step was not run there. Context: `driver_bench` and the llama.cpp download are in #1644; this is a limit of the prebuilt binary, not of the driver.
6. `[O]` **Fedora 45: `llama-bench` needs `libssl.so.3`** (`error while loading shared libraries: libssl.so.3`; Fedora 45 ships OpenSSL 4). `sudo dnf install openssl3-libs` fixes it, and the rerun gave 6230 / 105. Same #1644 context; not a driver fault.
7. `[O]` **Arch: `/etc/os-release` has no `VERSION_ID`.** The test harness used here (not part of the repository) read it and needed `${VERSION_ID:-rolling}`; scripts that parse `VERSION_ID` need the same fallback.
8. `[O]` No `BUG`, `WARNING`, `Oops`, lockup, hung-task or `Xid` line in the kernel log on any guest. `check_kernel_module.py` passes with gcc 12.2 to 16.2 and kernels 6.1 to 7.3, and the CUDA parity suite passes on all five.
9. `[T]` tg128 is 105 t/s on every run that ran and pp512 is 6200 to 6230 t/s, so there is no distro effect beyond noise (one run each). The Debian 13 LLM step took 109 s because of the cold model-cache read; the others took 17 to 18 s.

### Limits
One run per distro, VM guests (VFIO), a 4 GiB GPU, GSP-RM `580.196.07` only. The Debian, Fedora and Arch guests used the cloud kernels, which carry fewer drivers than the desktop kernels. The Vulkan benchmark only ran on Ubuntu (`vulkaninfo` was not installed on the others), so it is not compared. No display, modeset or multi-GPU test was run.
