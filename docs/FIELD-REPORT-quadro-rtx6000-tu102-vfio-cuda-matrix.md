# Field report follow-up: Quadro RTX 6000 (TU102) production CUDA matrix and root causes

Status: **observed on physical silicon, 2026-12-17.** This follow-up records the pass/fail production CUDA
matrix for the Quadro RTX 6000 (TU102GL, `10de:1e30`) in the Debian 13 `6.12.122` VFIO guest on matched
580.178.04 userspace, with root causes for the two nvdriver-vs-stock gaps. It follows the
[VFIO report](FIELD-REPORT-quadro-rtx6000-tu102-vfio.md) and the
[matched-580 report](FIELD-REPORT-quadro-rtx6000-tu102-vfio-matched-580.md). `[O]` = observed on this hardware, `[T]` =
stock driver observed on the same hardware, `[A]` = derived from source or arithmetic.

## Production CUDA matrix (follow-up, 2026-12-17) `[O]` `[T]`

Run on the matched 580.178.04 stack in the VFIO guest (`6.12.122` held kernel; stock 580 userspace; CUDA 13.2
cuBLAS/cuBLASLt libraries staged in the guest for the math tests; fan 98–100 %, 220 W cap confirmed with
`nvidia-smi -pm 1` + `-pl 220`). The nvdriver arm used `master` `c25c91a1` plus the two follow-up fixes
(`nvidia_rs.ko` sha256 `3429a610…`) with **`disable_cuda_p2=1`** and `driver_version=580.178.04` (the
*tested build* below); the stock
arm used stock 580.178.04 modules on the same card/guest. The matrix harness is a small CUDA program
exercising cuBLAS/cuBLASLt, the runtime API, fork, streams/events/graphs, managed memory, a 20 GiB
allocation, pinned async copies and a 31 s kernel, an NVML query script, and the repository's
`cuda-parity-suite` with an `sm_75` native cubin.

| Test | Stock 580.178.04 `[T]` | nvdriver `disable_cuda_p2=1` `[O]` | Result |
|---|---|---|---|
| NVML queries (name, temp, power, pstate, mem/gfx/SM clocks, throttle, mem info, ECC mode, fan count) | all 12 OK; ECC error query `Not Supported` | all 12 OK; ECC error query `Not Supported` | **PASS** |
| NVML controls (`SetPowerManagementLimit 220 W`, `SetFanSpeed_v2 100 %`) | 220000 mW readback; fan 100 % | 220000 mW readback; fan 98 % | **PASS** |
| cuBLAS FP16 GEMM (`1024³`, `cublasGemmEx` fp16→fp32) | `status=0`, 1024.0 | `status=0`, 1024.0 | **PASS** |
| cuBLAS BF16 GEMM (`1024³`, bf16→fp32) | `status=0`, 1024.0 | `status=0`, 1024.0 | **PASS** |
| cuBLAS INT8 GEMM (`1024³`, int8→int32) | `status=0`, 1024 | `status=0`, 1024 | **PASS** |
| cuBLASLt FP16 GEMM (`512³`) | `status=0`, 512.0 | `status=0`, 512.0 | **PASS** |
| 4 streams + events, 2-node CUDA graph | `d0=3` | `d0=3` | **PASS** |
| 3 concurrent forked CUDA processes/contexts | all OK | all OK | **PASS** |
| Managed memory 256 MiB + GPU/CPU prefetch | OK, value verified | OK, value verified | **PASS** |
| Pinned host 256 MiB `cudaMemcpyAsync` | H2D 13.05 / D2H 13.17 GB/s | H2D 13.03 / D2H 13.17 GB/s | **PASS** |
| Large allocation `cudaMalloc(20 GiB)` + memset + first/mid/last verify | alloc 1.6 ms, memset 35.7 ms, verified | alloc 1.4 ms, memset 33.0 ms, verified | **PASS** |
| Managed oversubscription: 4 GiB managed while 20 GiB device held | PASS, 621.9 ms | **FAIL** `cudaMallocManaged` error 999; kernel `rt UVM mmap ... rc=-12` | **FAIL** on the tested build (Finding 1) |
| Long kernel > 30 s (mapped-flag spin, 1 block) | 31.00 s, OK | 31.00 s, OK | **PASS** |
| Xid reporting: deliberate bad-address kernel (separate process) | sync 700; `NVRM: Xid (PCI:0000:01:00): 31 ...` | sync 700; GSP-RM MMU fault/RC lines + stock-format `NVRM: Xid (PCI:0000:01:00): 31, pid=…, name=…, channel …`; `nvidia-smi` healthy after | **PASS** |
| `cuda-parity-suite` (`sm_75` cubin) | all present-lib checks pass (cuFFT/cuRAND/NVRTC/cuSPARSE/cuSOLVER keys false because those CUDA libs are not installed in the guest) | stopped at `cuCtxCreate(&ctx_b, 0, dev): status=1`; kernel logged `rt RM_MAP_MEMORY handle=0x5c000015 status=0x1f` and `handle=0x5c0000a1 status=0x1f` | **FAIL** (Finding 2) |

### Finding 1: single managed allocation > 256 MiB returned CUDA error 999 / `UVM mmap rc=-12` on the tested build `[O]` `[A]`

On the tested build, with 20 GiB of `cudaMalloc` held, `cudaMallocManaged(4 GiB)` failed
(`cudaMallocManaged=unknown error`, CUDA error 999) and the kernel logged `nvidia_rs: rt UVM mmap [...] rc=-12`.
A size sweep without the 20 GiB allocation found that 64 MiB and 256 MiB succeeded, while
`256 MiB + 4 KiB`, 512 MiB, 1 GiB and 4 GiB all failed with 999. A 256 MiB managed allocation while
20 GiB of device memory was held succeeded, so the 20 GiB device allocation was not the cause.
Source at `c25c91a1` `[A]`: `KernelUvmBackend::managed_map_cpu_gpu` (`src/nvidia/kernel/uvm_node.rs`)
backed every managed mmap eagerly and called `eager_pages_admit_now`, whose `eager_pages_admit` rejected
`request > EAGER_MAX_BYTES` (`256 << 20`, `src/nvidia/src/uvm/managed.rs:831`, `va_space.rs:877`).
Stock UVM had no such per-mmap bound (`uvm_va_range_create_mmap` allocated only the range metadata);
the lazy managed mode (`uvm_managed=2` / stage S4b) was not wired in `c25c91a1`.
`master` `2cef8910`, which this branch is rebased onto, has no `EAGER_MAX_BYTES` per-request cap;
`eager_pages_admit` (`src/nvidia/src/uvm/va_space.rs`) admits a request when `in_use + request <= budget`.

**Re-run on `master` `b2e8705d`, 2026-12-22** `[O]`: the size limit is gone, but the time to allocate grew with
the square of the size. With a driver API test that writes the range on the CPU, sets it on the GPU and checks
it on the CPU, 64 MiB to 1 GiB passed, 2 GiB took 11.3 s to allocate, and 4 GiB did not finish in 25 s, with or
without 20 GiB of device memory held. Stock allocated the 4 GiB in under 1 ms and passed. The cause is the
fixed 1,024 buckets of `UvmCpuDmaLedger`, which holds one record per 4 KiB page `[A]`. With the growing
bucket table of PR #2251 every size passed, and 4 GiB allocated in 1.9 s, also with the 20 GiB held `[O]`.
#2251 was closed; `master` got the growing table with #2257 (`7f9e4bd6`) `[A]`. This test was not repeated on
that commit.

### Finding 2: second `cuCtxCreate` in one process fails with `RM_MAP_MEMORY` status `0x1f` on a 256 MiB BAR1 `[O]` `[A]`

On the tested build, `cuda-parity-suite` stops at `cuCtxCreate(&ctx_b, 0, dev): status=1`; the kernel logs two
`rt RM_MAP_MEMORY ... status=0x1f` refusals. This is the same 256 MiB-BAR1 CPU-map refusal documented on
TU117 (`#562`/`#1163`; `validate_bar1_map` in `src/nvidia/src/rmapi/alloc_registry.rs`, called from
`rmapi_node.c` map paths): the GPU has a 256 MiB BAR1 (`0x10000000`), and a context buffer placed above that
window could not be mapped. At `c25c91a1` `[A]` the only dynamic BAR1 is the LiveEngine one, which is
limited to GV100 (`rmapi_engine.rs` requires `VoltaGv100`); the GSP-RM path that TU102 uses had none. Our
three-process test passes because each process creates one context; multiple contexts in one process hit the
unmappable window.
`master` `2cef8910`, which this branch is rebased onto, has a GSP-RM dynamic BAR1 path with no chip check:
`plan_gsp_dynamic_bar1` (`src/nvidia/src/gpu/ga10x_gsp.rs`) plans it for non-MMU-v3 GPUs whose BAR1 is
smaller than client video memory, and `src/nvidia/kernel/ga10x_mem.rs` activates the plan.

**Re-run on `master` `b2e8705d`, 2026-12-22** `[O]`: fixed. The kernel log shows the dynamic window active
(`BAR1 dynamic window: active`, 256 MiB BAR1), and `cuda-parity-suite` runs to the end. All 106 result fields
equal the stock run on the same card. Both runs used the `sm_70` cubin from
`reports/checkpoints/native-hello-baseline-2da2fe783377` and report `passed: false`, because the cuBLAS,
cuBLASLt, cuFFT, cuRAND, NVRTC, cuSPARSE and cuSOLVER libraries were not installed.

## Suggested support-matrix update (for the maintainers to decide)

The `Quadro RTX / TITAN RTX / T-Series (RTX 8000–3000, T1200–T400)` row of `docs/GPU_SUPPORT_MATRIX.md` still
rates Core 50 % and CUDA 25 %, based on historical Quadro RTX 6000 items `#39`/`#544` and no current
master TU102 Quadro live verification. The base report (PR #1861) provides live TU102 (Quadro RTX 6000,
`10de:1e30`) VFIO evidence on bare `master` `c25c91a1`: default GSP-RM `580.178.04` boot, `nvidia-smi`/`-q`
enumeration, and clean unload/stock restore. The matrix above also compares CUDA operations and pinned
host-to-device and device-to-host copies against stock 580.178.04, on `c25c91a1` plus the two follow-up fixes
with `disable_cuda_p2=1`.

A possible edit (the report does not change the matrix itself):
- Core 50 % → 75 %: "Verified live GSP-RM 580.178.04 boot on Quadro RTX 6000 (TU102, VFIO, PR #1861 report)".
- CUDA 25 % → 50 %: "CUDA context and kernel tests and pinned host-to-device and device-to-host copies
  matched stock 580.178.04 on Quadro RTX 6000 (TU102, VFIO, this report; `c25c91a1` plus two follow-up
  fixes, `disable_cuda_p2=1`); `cuda-parity-suite` results equal stock on `b2e8705d`, without the CUDA math
  libraries (Finding 2)".
- Graphics and Display stay as they are: this was a headless VFIO guest with no monitor on the GPU.

Caveats for the maintainers: the first telemetry arm used 620.73.04 userspace against 580.178.04 GSP-RM
(14 `Invalid Argument` fields); the follow-up matched 580.178.04 userspace arm cleared all 14 (0 fields,
68 N/A, same as stock 580) and confirmed the `disable_cuda_p2=1` P0/7000 gain. 620 GSP-RM still did not boot
on TU102 (F-TU102-1); and the session did not test a cold card before any stock driver load (the first
nvdriver open followed a stock-module unload in the same boot) or 580.196.07.

## Limitations

- VFIO guest only; the matrix did not test bare-metal boot, cold GPU power-on before any stock driver,
  display/modeset, Vulkan/graphics, NVENC/NVDEC, cuFFT/cuRAND/NVRTC/cuSPARSE/cuSOLVER, suspend/resume, ECC
  error injection, multi-GPU, or 580.196.07.
- The matrix found two nvdriver-vs-stock gaps on this card with the tested build: managed allocations above
  256 MiB failed (Finding 1), and a second CUDA context in one process failed with a 256 MiB-BAR1 map
  refusal (Finding 2). On `b2e8705d` the second is fixed; the fix for the first reached `master` later, with #2257. Only those two cases
  were re-run there.
  Single-context CUDA, cuBLAS/cuBLASLt GEMMs (FP16/BF16/INT8), 3-process concurrency, 20 GiB allocation,
  pinned async copies, graphs/streams/events, a 31 s kernel and Xid reporting all matched stock on the tested
  build.
