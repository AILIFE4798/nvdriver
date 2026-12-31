# RMAPI client ABI — what a userspace client can do today

Status: [A] static read of upstream master (`a979cfec`). Every claim cites the file and line it
comes from; line numbers are from that head.

`nvidia_rs` publishes its own nodes (it does not register `/dev/nvidiactl` or `/dev/nvidia0`):
the RM API control node `/dev/nvidia-rs-rmapi-ctl`, one RM API GPU device node
`/dev/nvidia-rs-rmapi-gpu<minor>` per listed GPU, `/dev/nvidia-rs-uvm`, and the diagnostic node
`/dev/nvidia-rsctl` (`kernel-open/nvidia/rmapi_node.h:38-42`,
`kernel-open/nvidia/rmapi_node.c:12603,12705`, `docs/GPU_BRINGUP_GUIDE.md:293-296`).

## "protocol 2"

`nv_rs_protocol_version()` returns `2` (`src/nvidia/kernel/lib.rs:173-176`). It is the version of
the **diagnostic control protocol** served on `/dev/nvidia-rsctl`: the driver stores it in the
`protocol_version` module parameter and logs it at init
(`kernel-open/nvidia/diagnostic.c:26,43-45,218,255-256` —
`nvidia_rs: /dev/nvidia-rsctl protocol 2 (runtime_engines=1)`). It is **not** the version of the
RM API nodes; those speak the stock escape protocol described below.

## How a client talks to an RM API node

`nv_rs_rmapi_operations`, `nv_rs_rmapi_gpu_operations` and `nv_rs_rmapi_gpu_cdev_operations`
implement `open`, `release`, `unlocked_ioctl` (+ `compat_ioctl`), `mmap` and `poll`; there is no
`.read`, no `.write` and no `.llseek` (reads/writes fail, seeking returns `ESPIPE`)
(`kernel-open/nvidia/rmapi_node.c:12568-12595`). Data moves through `ioctl` (RM escapes, events
through `NV_ESC_RM_GET_EVENT_DATA`, `poll` wakes on them at `:12546-12566`), `mmap` (platform
IO) and `poll`.

The escape request is a plain `ioctl(fd, request, arg)` where
(`kernel-open/nvidia/ioctl_policy.h:24-53`):

- `_IOC_TYPE(request)` must be `'F'` (`0x46`), else `-ENOTTY`;
- `_IOC_DIR(request)` must be read|write (`_IOWR`), else `-EINVAL`;
- `_IOC_NR(request)` is the escape number, `_IOC_SIZE(request)` the size in bytes of the
  argument block pointed to by `arg` (at most `NV_RS_OUTER_MAX` = 16384, `ioctl_policy.h:18`);
- or the XFER envelope: `_IOWR('F', 211, 16)` with `struct nv_rs_xfer { u32 command; u32 size;
  u64 pointer; }` (`ioctl_policy.h:19-20,39-49`).

Escape numbers (`src/nvidia/src/rmapi/escape.rs:13-36`; the open kernel-interface escapes such
as `NV_ESC_CARD_INFO`, `ATTACH_GPUS_TO_FD`, `CHECK_VERSION_STR`, `RM_GET_EVENT_DATA` are listed
at `:3-8`; the C-only ones at `kernel-open/nvidia/rmapi_node.c:681-687`):

| escape | nr | notes |
|---|---:|---|
| `RM_CONTROL` | 0x2a | `0x20`-byte top block on the control node (`rmapi_node.c:11071`, `escape.rs:81`); the nested parameter size is command-specific: command `0x101` takes 40 bytes, other commands their caller-supplied `ctrl_size` up to `0x40000` (`rmapi_node.c:11078-11088`) |
| `RM_ALLOC` | 0x2b | `0x30` bytes for NVOS64-class allocs (`rmapi_node.rs:8121`); class 0x80 (`NV01_DEVICE_0`) consults `gpu_access` (`rmapi_node.c:11056-11059`) |
| `RM_ALLOC_OBJECT` / `RM_FREE` | 0x28 / 0x29 | |
| `RM_ALLOC_MEMORY` / `RM_MAP_MEMORY` / `RM_UNMAP_MEMORY` | 0x27 / 0x4e / 0x4f | |
| `RM_ALLOC_CONTEXT_DMA2` | 0x54 | `0x38` bytes (`rmapi_node.rs:8125`) |
| `RM_GET_EVENT_DATA` | 0x52 | 16-byte block, C handler `rmapi_node.c:11013-11051` |
| `REGISTER_FD` | 0xc9 | associates a control file with the calling file (`rmapi_node.c:10329,11000-11004`) |
| `QUERY_DEVICE_INTR` | 0xd5 | 8-byte `{ u32 intrStatus; u32 status; }`, device node only (`rmapi_node.c:10361-10379`) |
| `SET_NUMA_STATUS` | 0xd8 | 4-byte `{ s32 status }`, device node only, `CAP_SYS_ADMIN` (`rmapi_node.c:10381-10398`) |
| `EXPORT_TO_DMABUF_FD` | 0xd9 | (`rmapi_node.c:10401`, dispatch `:11007-11010`) |
| `ALLOC_OS_EVENT` / `FREE_OS_EVENT` | 0xce / 0xcf | handled in `rm_ioctl` (`escape.rs:5-6`) |
| `STATUS_CODE` | 0xd1 | last RM status |

Legacy NVOS-numbered requests are mapped to these stock escape numbers in
`src/nvidia/kernel/rmapi_node.rs:8120-8125` (e.g. NVOS64 `0x15` → `RM_ALLOC 0x2b`, 48 bytes;
NVOS02 `0x02` → `RM_ALLOC_MEMORY 0x27`, 56 bytes; NVOS39 `0x27` → `RM_ALLOC_CONTEXT_DMA2
0x54`, 56 bytes). The 32-entry `NV_ESC_CARD_INFO` reply (2304 bytes) is the largest
fixed-size *reply*; the largest block the escape table accepts is `LOCKLESS_DIAGNOSTIC` at
`0x3c34` bytes (`escape.rs:99`), within the 16384-byte `TOP_MAX`
(`src/nvidia/kernel/rmapi_node.rs:34`).

## First open of `/dev/nvidia-rs-rmapi-gpu<N>`

`nv_rs_rmapi_gpu_open_index()` (`kernel-open/nvidia/rmapi_node.c:10164-10216`) runs on every
open of a GPU node:

1. refuses with `-EPROTO` when the userspace driver version is unsupported
   (`:10167-10169`, `nv_rs_rmapi_driver_version_supported()`);
2. allocates the per-file context (`:10170-10175`);
3. takes the node lock; if the GPU is live and has an owner registered by probe, it pins the
   owner and — when `nv_rs_runtime_engines()` is on — calls `nv_rs_gpu_owner_runtime_start(owner)`
   (`:10176-10202`). That starts the **runtime worker**, which brings the engines up and parks
   with them live: this is why the GPU proc page warns that the direct `/dev/nvidia-rs-<bdf>`
   node is not the session node — its open runs the first-open path under `misc_mtx` with no
   runtime worker, and its park wait returns immediately (`docs/GPU_BRINGUP_GUIDE.md:253-258`);
4. calls `nv_rs_rmapi_gpu_open(state, gpu)` (`:10209`), which runs `Node::gpu_open(minor)`
   (`src/nvidia/src/rmapi/node.rs:6820-6838`): the first open **attaches** the GPU
   (`self.gpus.open(minor)`), marks the class database as swept and the copy-engine state as
   unknown if not loaded;
5. reads the pre-GSP attach registers once (`nv_rs_rmapi_read_attach_registers`, `:10120-10161`,
   called at `:10210-10211`; only chips that need them, `node.rs:6840-6853`).

After the open the GPU is listed as attached, "device objects can be made on it, but only the
controls that need no engine state answer" (`rmapi_node.c:10162-10166`).

`close`/`release` (`nv_rs_rmapi_release`, `:10232-10290`) closes the client object, releases the
GPU slot and trims page pools; it is **not** a stop request for the runtime worker — the unbind
(`nv_rs_rmapi_node_gpu_remove` → `nv_rs_gpu_owner_runtime_stop`) is
(`docs/GPU_BRINGUP_GUIDE.md:334-343`).

## "runtime engines armed for first open"

Probe ends with `nv_rs_rmapi_node_gpu_add` / `nv_rs_rmapi_node_gpu_reader` /
`nv_rs_rmapi_node_gpu_runtime(pdev, owner)` and logs
`Rust PCI/DMA preparation complete; runtime engines armed for first open`
(`kernel-open/nvidia/pci_driver.c:216-230`; the `runtime_engines=0` build logs the disabled
variant at `:228`). The "armed" state is the owner pointer stored on the GPU node by
`nv_rs_rmapi_node_gpu_runtime` (`rmapi_node.c:12978`) plus the engines not yet started. When a
client opens the GPU node, step 3 above turns that into a live session:
`nv_rs_gpu_owner_runtime_start(owner)` starts the runtime worker on the first open, and each
further open only bumps the worker's start count (`:10183-10188,10197-10199`). With
`runtime_engines=0` the node just attaches the GPU (`:10199-10202`).

## Minimal client handshake (what `nv-rs-rmapi-probe` does)

1. Find the GPU's minor: read `Device Minor: N` from
   `/proc/driver/nvidia/gpus/<bdf>/information` (`rmapi_node.c:1596`), node
   `/dev/nvidia-rs-rmapi-gpu<N>`.
2. `open(node, O_RDWR)` — the session open above.
3. `ioctl(fd, _IOWR('F', 0xd5, 8), &[u32; 2])` — `NV_ESC_QUERY_DEVICE_INTR`, the first escape a
   device node answers; prints the interrupt status word read from BAR0 `0x100`
   (`rmapi_node.c:10361-10379`) and the RM status word.
4. Read the proc information page; open `/dev/nvidia-rs-rmapi-ctl` and `/dev/nvidia-rs-uvm`
   while the session fd is held (`docs/GPU_BRINGUP_GUIDE.md:300-330`).
5. Closing the fd leaves the runtime worker parked; unbind the GPU to stop it
   (`docs/GPU_BRINGUP_GUIDE.md:334-343`).
