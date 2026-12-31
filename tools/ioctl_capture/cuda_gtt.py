#!/usr/bin/env python3
"""Bounded CUDA spill probe for a dedicated guest with a capped client heap."""
import argparse
from contextlib import ExitStack
import ctypes as C

from cuda_basic import _bind_cuda, _select_device, logged
from cuda_driver_api import DEVICE_PTR, HOST_PTR, SIZE, bind, call

MIB = 1 << 20
CUDA_ERROR_OUT_OF_MEMORY = 2


def pressure(cuda, target_mib):
    with ExitStack() as release:
        blocks = []
        total = 0
        for step in (64, 1):
            requests = (target_mib - total) // step
            for _ in range(min(requests, 700) if step == 1 else requests):
                ptr = DEVICE_PTR()
                size = step * MIB
                status = cuda.cuMemAlloc_v2(C.byref(ptr), size)
                if status:
                    print(f"cuMemAlloc_v2: held={total} MiB request={step} MiB status={status}",
                          flush=True)
                    if status != CUDA_ERROR_OUT_OF_MEMORY:
                        raise RuntimeError(f"unexpected CUDA allocation status {status}")
                    break
                release.callback(call, cuda.cuMemFree_v2, ptr)
                blocks.append((ptr, size))
                total += step
        print(f"held={total} MiB blocks={len(blocks)}", flush=True)
        # Keep all blocks live through readback so aliasing cannot hide behind reuse.
        for phase in ("memset", "HtoD"):
            for i, (ptr, size) in enumerate(blocks):
                if phase == "memset":
                    call(cuda.cuMemsetD8_v2, ptr, (i + 1) % 256, size)
                else:
                    call(cuda.cuMemcpyHtoD_v2, ptr, pattern(i, size), size)
            call(cuda.cuCtxSynchronize)
            for i, (ptr, size) in enumerate(blocks):
                buf = C.create_string_buffer(size)
                call(cuda.cuMemcpyDtoH_v2, buf, ptr, size)
                expected = (bytes([(i + 1) % 256]) * size if phase == "memset"
                            else pattern(i, size))
                if buf.raw != expected:
                    raise RuntimeError(f"{phase} readback mismatch in block {i}")
        if total < target_mib:
            raise RuntimeError(f"only {total} MiB allocated, expected {target_mib} MiB")


def pattern(index, size):
    return b"".join((index << 16 | page).to_bytes(4, "little") * 1024
                    for page in range(size // 4096))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target_mib", type=int, help="set above the configured VRAM ceiling")
    args = parser.parse_args()
    if not 0 < args.target_mib <= 65536:
        parser.error("target_mib must be between 1 and 65536")
    cuda = _bind_cuda(C.CDLL("libcuda.so.1"))
    bind(cuda, {"cuMemsetD8_v2": (DEVICE_PTR, C.c_ubyte, SIZE)})
    logged(cuda.cuInit, 0)
    device = _select_device(cuda, logged)
    context = HOST_PTR()
    logged(cuda.cuCtxCreate_v2, C.byref(context), 0, device)
    try:
        for run in (1, 2):
            print(f"pass={run}", flush=True)
            pressure(cuda, args.target_mib)
    finally:
        logged(cuda.cuCtxDestroy_v2, context)


if __name__ == "__main__":
    main()
