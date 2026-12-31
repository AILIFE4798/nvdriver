# RTX 3070 LHR GA104: paired VFIO CUDA smoke

## Scope

One physical MSI GeForce RTX 3070 LHR, PCI ID `10de:2488`, subsystem `1462:3909`, 8 GiB, tested on 2026-12-14. The host booted the GPU and its audio function directly into `vfio-pci`; separate disposable QEMU/KVM guests ran the stock and Rust drivers in that order. These are physical GPU results in guests, not bare-metal display or stability validation.

- Host and guest kernel: Ubuntu `7.0.0-48-generic`.
- Stock driver, NVIDIA userspace and GSP firmware: `580.196.07`.
- Rust driver: commit `a673369611de9fa49314579ff72f327b41150860` (base `cb9e2f66e0424651cd6b436fa664f2159b266a4e` plus test-only PR #1526), module SHA-256 `74c02cb42706878765d56ecf815c8447892a9c762de2bf9b4a17d35d67fb1b90`, `driver_version=580.196.07`.
- Both guests used `--rombar-off`, 4 GiB RAM, the same host kernel/userspace and `tools/vm/ga10x_cuda_smoke.py`.
- Before GPU use, `tools/validate_all.sh` returned success with 2,642 Cargo tests and both software guest checks passing. Optional reference-input checks and the strict parity ledger were skipped because their inputs were unavailable. The empty-target live control passed.

## Observed results

Both guests returned `NV_RS_VFIO_RUN_END rc=0`, `NV_RS_VFIO_RMMOD_OK` and the runner's `clean_unload=true`. The stock guest reported 7,840 MiB CUDA memory; the Rust guest reported 7,820 MiB. Both identified the device as `sm_86` and passed the following smoke checks:

| Check | Stock | Rust |
|---|---|---|
| Vector add, D2D copy and event | OK | OK |
| Global atomic sum, 16,384 elements | OK | OK |
| Pinned host asynchronous transfer | OK | OK |
| Managed memory, 1,024 elements | OK | OK |
| CUDA graph, 2,048 elements | OK | OK |
| Virtual memory management | OK, 2,048 KiB granularity | OK, 2,048 KiB granularity |
| Concurrent two-process compute | OK | OK |

Both printed `GA10X_CUDA_SMOKE_PASS`. The Rust log also contained `rt UVM cmd=0x4b rc=0 rmStatus=0x10006` lines; the smoke checks still passed. These lines are reported without assigning a cause.

The vector/event timing is a single small smoke measurement, not a performance benchmark. Graphics, display output, video engines, long-running stability and cold GPU POST were not tested. After the guests exited, the host was booted normally and the stock driver and its model service were verified.

## Matched local-model experiment

In a separate VFIO-first session on the same GPU and kernel, stock and Rust guests ran Ollama `0.40.21` with the same locally cached Ornith 9B model (model blob SHA-256 `af63361d2ac3ba2cb454f440842e345b926a50fe89cbdbe6a55160f32fc28e93`). The Rust module was built from the same commit as above; its SHA-256 in this build was `047a2e72e6272557f5a6b432e0f632e51b4f11183d2ae94b17bfed1e48f4a417`. The required validation command passed again before the experiment; the same optional reference inputs were unavailable.

Each guest had 16 GiB RAM and four virtual CPUs. The existing model directory was shared read-only from the host. Both guests blocked `nvidia_modeset` and `nvidia_drm` inside the guest, because an initial stock-only attempt loaded `nvidia_modeset` and could not unload the core driver; that failed attempt is excluded from the table. Neither display module was required for these headless runs. Both measured guests subsequently returned `rmmod_ok=true` and `clean_unload=true`.

The `/api/generate` request used `raw=true`, prompt `Explain three practical ways to make a Python data-processing script reliable. Give concise numbered steps.`, `temperature=0`, `seed=42`, `num_ctx=2048`, `num_predict=96`, `num_gpu=99`, and `num_thread=4`. After one warm-up, three generations were measured per guest. Ollama reported 5,291,659,755 bytes in VRAM for each; all warm-up and measured response byte hashes matched (`af08d9eac4a354af2d3a86253eb04c0e8c7c2df311283f7a46f0a92a578a2e52`).

| Measure | Stock 580.196.07 | Rust |
|---|---:|---:|
| Warm generation, tokens/s | 71.18, 71.18, 71.05 | 70.91, 70.18, 70.83 |
| Median warm generation, tokens/s | 71.18 | 70.83 |
| Median reported prompt evaluation, tokens/s | 501.16 | 504.47 |

These are short, sequential single-GPU samples with a 19-token prompt and 96 generated tokens. The stock run preceded the Rust run, the model was accessed through 9p, and repeated prompts may benefit from caches; startup and warm-up are excluded from the table. This does not establish a general performance difference, long-context behavior, production-model behavior or long-term stability. The Rust guest emitted UVM/RM status messages during model discovery even though the model run and unload passed; the messages are not interpreted here. The host was then rebooted to the normal NVIDIA driver and its model service was verified with an authenticated synthetic request.
