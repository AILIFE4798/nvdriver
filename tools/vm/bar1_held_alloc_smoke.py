#!/usr/bin/env python3
"""Small-BAR1 check: new CUDA contexts must come up while most low video memory is already allocated.

On a GPU whose PCI BAR1 is smaller than its video memory, the driver cannot map all of VRAM through
BAR1 at once. The failure this catches (#1577, fixed by #1913) needs low video memory to be occupied:
a new context's own buffers then land above the BAR1 window, `RM_MAP_MEMORY` returns 0x1f and
`cuCtxCreate` fails. A test that frees its large allocation first does not see it; it passed on the
commit before #1913.

So this script keeps a large allocation alive in one process and, while it is held, starts fresh
processes that each create a context and run a small kernel (the worker of `ga10x_cuda_smoke.py`).

Run it in the guest of `tools/vm/run_vfio_guest.py`, after `nvidia-smi`:

    --cmd 'python3 /repo/tools/vm/bar1_held_alloc_smoke.py'

It prints `BAR1_HELD_ALLOC_PASS` and exits 0 when every context came up and computed the right
result, otherwise `BAR1_HELD_ALLOC_FAIL` and exits 1. Check the guest log for
`RM_MAP_MEMORY ... status=0x1f` as well.

A card with a Resizable BAR capability can stand in for a small-BAR1 card. On the host, with the card
idle on vfio-pci and no guest running (size index 6 = 64 MiB, 7 = 128 MiB, 8 = 256 MiB, ... 13 = 8 GiB):

    echo <bdf> > /sys/bus/pci/devices/<bdf>/driver/unbind
    echo 8 > /sys/bus/pci/devices/<bdf>/resource1_resize
    echo <bdf> > /sys/bus/pci/drivers_probe

Write the original index back afterwards (a reboot also restores the firmware default).
"""
import argparse
import ctypes
import multiprocessing as mp
import queue
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ga10x_cuda_smoke as smoke  # noqa: E402

MIB = 1 << 20
CONTEXT_TIMEOUT_S = 60  # per fresh context: process start, context create, one small kernel


def hold(cuda, total_mib, chunk_mib):
    """Allocate `total_mib` in `chunk_mib` pieces and return the handles; stops at the first refusal."""
    held = []
    for _ in range(total_mib // chunk_mib):
        handle = ctypes.c_uint64()
        if cuda.cuMemAlloc_v2(ctypes.byref(handle), chunk_mib * MIB) != 0:
            break
        held.append(handle)
    return held


def run_contexts(count, timeout=CONTEXT_TIMEOUT_S):
    """Start `count` fresh processes one after another; each runs the smoke worker. Returns its replies.

    A worker that does not answer within `timeout` seconds is stopped and reported as an error, so a
    context stuck on the GPU cannot keep the parent from releasing its memory and printing a verdict."""
    spawn = mp.get_context("spawn")
    replies = []
    for worker_id in range(1, count + 1):
        replies_queue = spawn.Queue()
        proc = spawn.Process(target=smoke._worker, args=(worker_id, replies_queue))
        reply = None
        try:
            proc.start()
            deadline = time.monotonic() + timeout
            while reply is None:
                alive = proc.is_alive()  # read first: a reply put just before exit is still fetched below
                try:
                    reply = replies_queue.get(timeout=0.2)
                except queue.Empty:
                    if not alive:
                        reply = (worker_id, f"ERR:exited with code {proc.exitcode} and no reply")
                    elif time.monotonic() >= deadline:
                        reply = (worker_id, f"ERR:no reply within {timeout} s")
            replies.append(reply)
        finally:
            if proc.pid is not None:
                if reply is not None and not reply[1].startswith("ERR:no reply"):
                    proc.join(timeout=15)  # it answered or already exited: let it finish on its own
                if proc.is_alive():
                    proc.terminate()
                    proc.join(timeout=5)
                if proc.is_alive():
                    proc.kill()
                    proc.join(timeout=5)
            replies_queue.close()
            replies_queue.cancel_join_thread()
    return replies


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hold-mib", type=int, default=3072, help="video memory to keep allocated (default 3072)")
    parser.add_argument("--chunk-mib", type=int, default=256, help="size of each held allocation (default 256)")
    parser.add_argument("--contexts", type=int, default=3, help="fresh contexts to start while it is held (default 3)")
    args = parser.parse_args(argv)
    if args.chunk_mib < 1 or args.contexts < 1 or args.hold_mib < args.chunk_mib or args.hold_mib % args.chunk_mib:
        # A remainder would never be allocated, and the run would then fail as a short hold.
        parser.error("need contexts >= 1 and hold-mib a positive multiple of chunk-mib")
    if args.chunk_mib * MIB > ctypes.c_size_t(-1).value:
        # ctypes would wrap the byte count, and a tiny allocation would then count as the whole chunk.
        parser.error("chunk-mib does not fit in size_t")

    try:
        passed = check(smoke.load_cuda(), args)
    except (RuntimeError, OSError) as exc:  # a CUDA step (smoke.ck), libcuda missing, or a process that cannot start
        print(f"BAR1_HELD_ALLOC: error: {exc}", flush=True)
        passed = False
    print("BAR1_HELD_ALLOC_PASS" if passed else "BAR1_HELD_ALLOC_FAIL", flush=True)
    return 0 if passed else 1


def check(cuda, args):
    """Hold the memory, start the contexts, release everything; True when the run counts as a pass."""
    smoke.ck("cuInit", cuda.cuInit(0))
    dev = ctypes.c_int()
    smoke.ck("cuDeviceGet", cuda.cuDeviceGet(ctypes.byref(dev), 0))
    ctx = ctypes.c_void_p()
    smoke.ck("cuCtxCreate_v2", cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev))
    held, replies, released = [], [], True
    try:
        held = hold(cuda, args.hold_mib, args.chunk_mib)
        print(f"BAR1_HELD_ALLOC: holding {len(held) * args.chunk_mib} of {args.hold_mib} MiB", flush=True)
        replies = run_contexts(args.contexts) if held else []
        for worker_id, verdict in replies:
            print(f"BAR1_HELD_ALLOC: context {worker_id}: {verdict}", flush=True)
    finally:
        # Try every release even after a failure, so one refused free does not leave the rest held.
        for handle in held:
            released = cuda.cuMemFree_v2(handle) == 0 and released
        released = cuda.cuCtxDestroy_v2(ctx) == 0 and released
    if not released:
        print("BAR1_HELD_ALLOC: error: a free or the context destroy failed", flush=True)
    # A hold that got less than asked would let every context pass without testing anything.
    return (released and len(held) * args.chunk_mib == args.hold_mib and len(replies) == args.contexts
            and all(verdict == "OK" for _, verdict in replies))


if __name__ == "__main__":
    sys.exit(main())
