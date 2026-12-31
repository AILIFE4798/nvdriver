# CMP 50HX — PyTorch and llama.cpp parity on master `b2e8705d` (v1, 2026-12-22 10:41 CET)

**Scope:** NVIDIA CMP 50HX (`10de:1e09`, TU102-100) only. **Host:** cachyos-x8664, kernel `7.3.9-1-cachyos`, stock userspace/kernel `610.43.03`, GSP-RM `580.178.04` for nvdriver. **Run:** 2026-12-22 10:39:52–10:40:15 CET on the local test host (raw run logs stayed host-local and are not part of this repository). Stock restored at end (`RESTORE_DONE stock_nvidia=1 nvidia_rs=0 rc=0`, display-manager active). Arm: merged master `b2e8705d` (`ko-master-b2e8705d.ko`, sha256 `b5af6b59…`), BAR1 16 GiB (ReBAR).

## PyTorch 2.13.0+cu130 CUDA parity

- `cuda_available: true`, `device_count: 1`, `cudnn: 92000`, `cuda_version: 13.0`.
- **All 12 CUDA parity checks identical to stock** (`passed: true`): **10 digest values + 2 boolean checks** — digests `matmul_fp32 54cb57e6ca6a170a`, `matmul_fp16 306ebde3ef3125d1`, `matmul_bf16 1023ac9c5a04fd28`, `conv2d 11eaa7da1af4547a`, `softmax 45226314be9597d3`, `layernorm a240fb48cc9e2937`, `sum 360aad1ed5a9ef25`, `argmax ed405320e9932ea6`, `d2d_copy 20f1f1a0d4c2e398`, `pinned_roundtrip d85aa031769a2ac8`; booleans `pinned_roundtrip_equal: true`, `alloc_1gib_ok: true`.
- Device properties identical (`NVIDIA CMP 50HX`, major 7, minor 5, 56 SMs); only `total_memory` differs as known: `10263986176` vs stock `10274209792` (−9.75 MiB, 580 vs 610 GSP-RM heap range); `mem_get_info` free `10125574144` vs `10129637376`.

## llama.cpp (SmolLM2-135M-Instruct-Q4_K_M.gguf, CUDA backend, `-ngl 99`)

- **Completion parity:** greedy prompt `"The capital of France is"`, `n_predict 32`, `temperature 0`, `seed 42` → identical content and SHA-256 prefix `c0353e855daffe62` on stock and nvdriver; `tokens_predicted: 32`; `predicted_per_second` 631.62 (nvdriver) vs 621.98 (stock), `prompt_per_second` 139.5 vs 125.1.
- **`llama-bench` (CUDA, ngl 99):** pp32 4746.72 vs 4705.38 t/s; tg16 559.46 vs 558.17 t/s — parity.
- CUDA backend loaded on both arms (`ggml_cuda_init: found 1 CUDA devices`, VRAM 9798 MiB stock / 9788 MiB nvdriver).

## Notes

- First workloads run (10:36) ran llama.cpp on CPU because `libggml-cuda.so` could not resolve `libcudart.so.13`/`libcublas*.so.13` without the cu13 library path; fixed by adding `CUDALIB` to `LD_LIBRARY_PATH` in the completion probe and workloads runner. PyTorch parity was already valid in that run and is unchanged in this one.
- NCCL multi-GPU is not applicable to the single CMP 50HX in this host; not claimed.
- Still open on this card: Addressing Mode/`pageable_memory_access` (HMM H2/H3), `total_mem` (580 vs 610 GSP-RM), thermal fields on master (`GPU Shutdown Temp` fixed by #2233; `Memory Max Operating Temp` and `Retired Pages` become stock `N/A` reporting by #2233 and remain open), Graphics/PRIME (#172), S3/RTD3, fault recovery, NVENC/NVDEC (engines masked on CMP 50HX).

## Evidence

- Raw run outputs (`stock-torch.json`, `master-torch.json`, `stock-llama.json`, `master-llama.json`, `llama-bench` tables, `nvidia-smi -q`, dmesg) and the local probe scripts stayed on the test host and are not committed; the PyTorch probe is a local `torch.cuda` digest script (10 tensor-operation digests + `pinned_roundtrip_equal` and `alloc_1gib_ok`), and llama.cpp ran `SmolLM2-135M-Instruct-Q4_K_M.gguf` with `-ngl 99`. All published numbers are in this report.
