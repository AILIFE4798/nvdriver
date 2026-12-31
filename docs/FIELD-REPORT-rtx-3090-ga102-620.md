# Field report: GeForce RTX 3090 (GA102), Linux 7.3.8: GSP-RM 620.85.02 boot, NVML, and CUDA

Status: **observed on physical silicon, 2026-12-15/16.** Branch `work/620-ga102` starts from
`origin/master` `77a2df42` and cherry-picks the checked R620 boot/easset work from the
`pr-1433` branch (`0ecceb09`, `1a5b1f61`, `9c397b29`, originally `1ff036ea`, `8ff9e75d`,
`d01b680c`; the conflict in `ga10x_gsp.rs` resolved to current master's `StaticInfo::pma` and
test helper layout), plus the 620 v30 `ALLOC_MEMORY` wire-layout fix (`6f3d7dad`).

## Environment

| Item | Value |
| --- | --- |
| GPU | NVIDIA GeForce RTX 3090 (GA102), 24 GiB, `0000:0a:00.0` |
| Stock reference | NVIDIA open kernel modules `620.85.02` |
| Firmware | `/lib/firmware/nvidia/620.85.02/{gsp,ucodes}_ga10x.bin` |
| Kernel | `7.3.8-arch1-1` |
| Build | `cargo test --workspace`, `make modules`, `tools/check_kernel_module.py`, `tools/test_kernel_unit.sh` (`273 passed`), `tools/verify_gmc_boot_native.py` (`603 cases`), `tools/verify_gmcapi_events.py`, `tools/verify_libos_oom.py` (`708 cases`) |

## Load line

Stock `nvidia_drm`, `nvidia_modeset`, `nvidia_uvm`, and `nvidia` were unloaded, then:

```sh
sudo insmod kernel-open/nvidia_rs.ko \
  pci_target=0000:0a:00.0 runtime_engines=1 ga10x_gsp=1 \
  ga10x_gsp_rm=620.85.02 gsp_abi=620 uvm_sysfs_compat=1
sudo bash tools/bind_dev_nodes.sh --bind
```

`uvm_sysfs_compat=1` is required for CUDA 620 userspace: without it `cuInit` returns `999`.

## Observed `[O]`

- Profile selection: `nvidia_rs: ga10x_gsp_rm=620.85.02: driver profile 620.85.02`.
- GSP boot bundle selected `4` (`620.85.02`); `gsp_ga10x.bin` (`0x1165000` `.fwimage` bytes)
  and `ucodes_ga10x.bin` (`0x3587400` bytes, radix3 at `0xbbf3d000`) loaded.
- Checked path took WPR2 `0x5f6a00000/0x5f6b00000`, ELF `0x5fec90000`, FRTS `0x5ffe00000`,
  ran FWSEC-FRTS and Booter Load, linked the status queue (`0x7f` entries), sent
  `GMCAPI GSP_INIT` (`0x250` bytes) and received `GSP_INIT` status `0` (`0x490` bytes static
  info): `NVIDIA GeForce RTX 3090`, FB length `0x600000000`, 7 FB regions, client/device
  `0xc2000007/0xabcd0080`.
- `nvidia-smi -L`: `GPU 0: NVIDIA GeForce RTX 3090 (UUID: GPU-f419e978-660d-cba9-a74c-10a58effdea0)`;
  query: `NVIDIA GeForce RTX 3090, 620.85.02, 24576 MiB`.
- CUDA driver API smoke: `cuInit(0)=0`, device count `1`, context create, 1 MiB
  `cuMemAlloc`, `cuMemcpyHtoD`/`D2H` roundtrip bit-exact, free/context destroy all `0`; a
  second run allocated and `cuMemsetD8`'d 512 MiB successfully.
- Close/teardown: `GSP_SUSPEND`, mailbox0 suspended, FWSEC-SB, Booter Unload, clean stop.
- Stock `nvidia_drm`/`nvidia_modeset`/`nvidia_uvm`/`nvidia` modules were restored afterwards;
  `nvidia-smi` reports stock `620.85.02` and no `nvidia_rs` module remains loaded.


## Notes / not covered

- `rt RM_CONTROL cmd=0x2080012f status=0x56 size=1824` (`GPU_QUERY_ECC_STATUS`) is logged but
  does not block NVML or CUDA; GeForce ECC handling can be revisited.
- The 620 profile class database still lists AD10x chips only; `GET_CLASSLIST_V2` on GA102
  therefore forwards to GSP-RM instead of the local CPU-RM database.
- KMS/modeset and compositor experiments from the old local branch are intentionally not
  carried forward.
