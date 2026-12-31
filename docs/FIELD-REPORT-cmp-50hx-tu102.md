# Field report: NVIDIA CMP 50HX (TU102-100, 10 GiB, 64 MiB BAR1) on bare `master` and with #1858: GSP-RM `580.178.04` boots, dynamic BAR1 unblocks CUDA

Status: **observed on physical silicon, 2026-12-18.** Three boots on the same card and host (one bare-master arm, two #1858 arm boots):

- bare `master` `f0d31766`, no PRs stacked: GSP-RM boots, then `bar1_identity()` fails with EINVAL;
- PR #1858 head `17b6178b` merged on `f0d31766` (merge `330b01cf`, tree from `git merge`, no other changes), first #1858 boot: BAR1 setup, session open, `nvidia-smi`, `rm_issue_rate` and a CUDA smoke pass, clean teardown and stock restore;
- the same #1858 module, second #1858 boot: CUDA Parity Suite with the stock reference on the same boot, stability repeats / multi-thread stress and `nvidia-smi -q` telemetry.

`[O]` = observed on this hardware. `[A]` = derived from source, recorded data or arithmetic, not measured here.

Redacted: hostnames, user names, LAN addresses, GPU UUID, filesystem UUIDs, local paths.

### GPU, PCI ID, VBIOS & BARs

- NVIDIA CMP 50HX (TU102-100-A1, `10de:1e09`, subsystem `10de:1554`), 10 GiB GDDR6, `10240 MiB` reported. Headless mining card, no display outputs, single PCI function `0000:01:00.0` (3D controller).
- VBIOS `90.02.60.00.1A`; `PMC_BOOT_0 162000a1`, GSP debug fuse 1 (prod).
- BAR0 16 MiB, **BAR1 64 MiB** (`0x4000000`, Region 1 `0x6000000000-0x6003ffffff`), BAR3 32 MiB. BAR1 is smaller than video memory and smaller than the GSP-RM client heap base (below).
- The card's vendor compute speed-select lock was released before OS load with the community EFI unlock (`50HXUNLK.EFI` v1.1.22) so the hardware reports `Tensor FP32-Acc Rate: full`. This is outside nvdriver: without that pre-boot change the card runs at the stock 1/32 compute rate. The pre-GSP probe therefore reads `rate=2` (Full), `plm=0xffffff8f`, `ss0=0x88888888`, `ss1=0x8`, `status=2` (AlreadyUnlocked; no writes).

### Test environment

- Host: CachyOS, kernel `7.3.9-1-cachyos` (`#1 SMP PREEMPT_DYNAMIC`, built with the tree's `rust-toolchain.toml`, rustc 1.100.0). Display on the Intel iGPU (`i915`), the CMP 50HX is headless.
- Stock driver `620.85.02` (open kernel modules) loaded at boot; a one-shot systemd service, ordered before `plasmalogin.service`/`display-manager.service` and after `systemd-udev-settle.service`, unloads the stock modules, runs the probe and restores the stock driver. No process had opened the GPU before the test.
- nvdriver module built with `LLVM=1 make modules`, `tools/check_kernel_module.py` passed (`largest_stack 1016`). Both arms used the same R580 firmware: `gsp_tu10x.bin` 580.178.04, sha256 `369602eb3c63a398c0532052317938389a3d29e0f5660179dd15b47cda177df2`.
- `insmod` options in both arms: `pci_target=0000:01:00.0 ga10x_gsp=1 gsp_abi=580 runtime_engines=1 unlock_ada_tensor=1`. GSP-RM release resolved to `580.178.04` (`GSP-RM release (580.196.07 = 1, else 580.178.04) 0`).
- Arm A (bare master): `nvidia_rs.ko` sha256 `24c470c95ea49d000fb387055e5a13f659c7647794c6efd1c1bb8944a1623ab8`.
- Arm B (#1858): `nvidia_rs.ko` sha256 `988fa82a3ab29c609f3be04962a7427384ea4fff77606012e48c7838196ff872`.
- Userspace for the probes: installed `nvidia-smi` and `rm_issue_rate` run through the tree's `tools/rmapi_namespace_launcher.py` (`--gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=0000:01:00.0`), and a small `cuda_smoke.py` (`cuInit`, `cuDeviceGetCount`, `cuDeviceGet`, `cuDeviceGetName`, `cuDeviceTotalMem_v2`, `cuCtxCreate_v2`, `cuCtxDestroy_v2`).

### Arm A: bare `master` `f0d31766` - GSP-RM boots, `bar1_identity()` fails `[O]`

Boot 16:57:27-16:57:40 CET. `insmod` rc=0, device minor 0. Bring-up notes in order:

```text
ga10x: PMC_BOOT_0, GFW boot, WPR2 hi, GSP debug fuse 162000a1 3ff 0 1
ga10x: pre-GSP tensor speed-select (status, plm, ss0, ss1) 2 ffffff8f 88888888 8
ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 27fe000 27fee00
ga10x: booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000
ga10x: GSP-RM up: ms after booter-load, result 4a3 0 0 0
ga10x: static info: FB length, heap base, limit, BAR1 root 280000000 4a60000 273faffff 277454000
ga10x: GR0 context buffers: main, PM, patch, FECS event 138000 ca00 5000 10000
ga10x: heap split: user video memory from, to, kernel-side from, to 4a60000 26ebfffff 26ec00000 273e00000
ga10x: BAR1 window: setup failed (error, rollback error) ffffffffffffffea 0 0 0
kernel-side RM setup failed: GSP-RM unloaded (error) ffffffffffffffea 0 0 0
gmc: GSP-RM stopped cleanly after a failed setup; the next open boots it again
```

- `GSP-RM up` in 1187 ms, then `bar1_identity()` fails before any loopback write: there is no `BAR1 check:` note.
- `[D]` (`src/nvidia/kernel/ga10x_mem.rs` on `f0d31766`): `bar1_identity()` computes `bar1_identity_extent(0x4000000, 0x280000000) = Some((0x4000000, 1))`, `bar1_check` calls `fw::bar1_probe_va(client_base=0x4a60000, client_last=0x26ebfffff, mapped_len=0x4000000)`, which requires a 4 KiB page inside both `[client_base, client_last]` and `[0, mapped_len)`. `client_base` is the GSP-RM `heap_base` (74.375 MiB), above the 64 MiB BAR1, so the intersection is empty: `None` -> `EINVAL` (-22), `BAR1 window: setup failed (error, rollback error) ffffffffffffffea`.
- All 5 session-open attempts (session helper, `nvidia-smi -L`, `nvidia-smi --query-gpu`, `rm_issue_rate 0`, `cuda_smoke.py`) repeated the same sequence: GSP-RM up in 1.17-1.19 s, BAR1 setup EINVAL, clean GSP-RM stop. Session open returned `EINVAL`; userspace saw `No devices found.`, `Cannot open /dev/nvidia0: Invalid argument` and `cuInit: rc=100`.
- `unbind` + `rmmod nvidia_rs` rc=0, no Xid; stock `620.85.02` reloads and `nvidia-smi -L` sees the card. `BAR0RD` under nvdriver: `409650=ffffff8f 409664=88888888 409668=00000000 40966c=00000008 409660=000000f3` (unlock intact); after unload the GPU is in D3 (`ffffffff` everywhere).

This failure is distinct from the `0xbad0accf` value-mismatch in #771: it stops earlier, on probe-page selection. #1811 and #1883 do not change this path.

### Arm B: PR #1858 head `17b6178b` on `f0d31766` - dynamic BAR1 works `[O]`

Boot 17:42:46-17:42:53 CET, same harness and options. `insmod` rc=0, device minor 0; pre-GSP probe identical (`2 ffffff8f 88888888 8`).

| Step | Result |
|---|---|
| GSP-RM boot | `GSP-RM up: ms after booter-load, result 49e 0 0 0` (1182 ms); static info identical (`FB 0x280000000`, `heap_base 0x4a60000`, `limit 0x273faffff`, `BAR1 root 0x277454000`) |
| BAR1 setup | `ga10x: BAR1 window: dynamic (bytes, PD1, PD0, root) 4000000 273dfe000 273dfd000 277454000` |
| BAR1 loopback | `ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0` |
| RM setup continues | `GR0 global buffers` (bundle CB, pagepool, attribute CB, RTV CB), `runlists: GR0, CE2` (`NVDEC0`/`NVENC0` masked `ffffffffffffffff`, copy engines not exposed), `CE scrubber active`, `RUSD buffer linked (664cd000, 0, 1f4, 1)`, `golden: channel / promote / 3D class c597` status 0, `events: on (rc, GPU, TOP_EN) 0 100 5 0`, MSI `msi# 1, top 5, nleaf 2 0` |
| Session open `/dev/nvidia-rs-rmapi-gpu0` | ok: `Model: NVIDIA CMP 50HX`, IRQ 156, `DMA Size: 47 bits`, `Device Minor: 0`, `Tensor FP32-Acc Rate: full` |
| `nvidia-smi -L` | rc=0: `GPU 0: NVIDIA CMP 50HX` |
| `nvidia-smi --query-gpu=name,memory.total,driver_version` | rc=0: `NVIDIA CMP 50HX, 10240 MiB, 620.85.02` (the installed userspace version is adopted by the pre-existing auto-negotiation; GSP-RM remains `580.178.04`) |
| `rm_issue_rate 0` | rc=0: `gr_info` GPU_CORE_COUNT 3584, TENSOR_CORE_COUNT 448, `GFX_CAPABILITIES 15` `{2d,3d,compute,i2m}`; 5 constructed falcons; 7 engines; `NVDEC0`/`NVENC0` class query `0x20800124` returns `0x3d`; `gpu_info` returns `0x1f`, `fifo_device_info` returns `0x1b` with 0 entries (not touched by this PR; bare master never reached this call) |
| CUDA smoke | rc=0: `cuInit: rc=0`, `cuDeviceGetCount: rc=0` (1), `cuDeviceGetName: rc=0` (`NVIDIA CMP 50HX`), `cuDeviceTotalMem_v2: rc=0` (`10370023424`), `cuCtxCreate_v2: rc=0`, `cuCtxDestroy_v2: rc=0`, `CUDA_SMOKE_OK` |
| Teardown | UVM page directory/page tables torn down, `events: stopped` (GR0 seen 0, GSP seen 1), video memory `peak 0xaea000`, `in use 0x5000`, `reserved 0x5200000`; `fwsec-sb` 0, `booter-unload` ok (`WPR2 lo 0x1ffffe00`); unbind + `rmmod nvidia_rs` rc=0, no Xid |
| Stock restore | `modprobe nvidia` ok, `nvidia-smi -L` sees `NVIDIA CMP 50HX`; tainted bit set unchanged from pre-test (`12288`) |
| Unlock state | `BAR0RD` under nvdriver `409650=ffffff8f 409664=88888888 409668=0 40966c=8 409660=f3`; after unload D3 `ffffffff` |

`[D]` (`ga10x_mem.rs` on `17b6178b`): `let dynamic = kind == fw::Bar1Invalidate::Turing && !v3 && self.client_base >= vram;` is true here (`0x4a60000 >= 0x4000000`). PD0 entries above `[0, vram)` are left sparse and the shared MMU v2 dynamic BAR1 allocator is initialised under the GSP-RM root; the loopback probe maps a private 4 KiB page through it, and `bar1_mapped` is not published as an identity extent.

### CUDA Parity Suite `[O]`

The second boot of the same #1858 module (`988fa82a…`) ran the in-tree `tools/cuda_parity_suite.c`
with pip CUDA 12.9 user libraries on `LD_LIBRARY_PATH`: **`passed: true`, 37/37 `*_ok` checks**.
Covered: memory and transfers (memset, H2D/D2H, D2D, zero-copy, mapped host memory, 2D copy),
streams/events, stream memory ops, multi-process IPC, multiple and primary contexts, WMMA/shuffle
kernels, UVM/managed memory, global symbols, 2D textures, 3D surfaces, graphs (capture, child
graphs, memory nodes), VMM (2 MiB granules), cuBLAS SGEMM/tensor/batched, cuBLASLt, cuFFT 1D/2D,
cuRAND, cuSPARSE, cuSOLVER and NVRTC. The device reports CC 7.5, 56 SMs, 1545 MHz SM / 7001 MHz
memory, 320-bit bus, 5 MiB L2, 3 async engines, `pageable_memory_access: 0`. Digests matched the
stock reference run on the same card (e.g. `cublas_sgemm 0x9ae69dc5`, `cublas_tensor 0xea699dc5`, `cufft 0xa040fd07`,
`cufft2d 0x172a25d6`, `curand 0x3322e91b`, `nvrtc 0x33558dc5`, `cusparse 0xb8b96ac5`,
`cusolver 0x1f2ae445`); the first attempt ran without `libcusparse`/`libcusolver` staged and
reported only `cusparse_ok: false` / `cusolver_ok: false` — with those two libraries present the
same suite passed. Teardown after the suite was clean (`rmmod` rc=0, no Xid, stock restored).
The suite binary was built with `cc -O2 -Wall -Wextra -I tools tools/cuda_parity_suite.c -ldl -o cuda-parity-suite`.

**Stock reference, same card and libraries:** the same suite run under stock `620.85.02` after the
driver had been restored also returned `passed: true`, and all 25 digests are identical between the
two drivers (24 scalar digests plus the 4-entry `kernel_digests` list; e.g. cuBLAS/cuFFT/cuRAND/
cuSPARSE/cuSOLVER/NVRTC/UVM/graph/VMM values above match stock exactly). Device attributes are also
equal except two fields: `total_mem` (nvdriver `10370023424` vs stock `10278797312`, +87 MiB) and
`pageable_memory_access` (nvdriver `0`, stock `1`).

### Reproduce

Run this block from the repository root as root while staying in the checkout (`sudo bash`, not
`sudo -i`, which would change to `/root`): the module load/unload, the sysfs write, the firmware
install and `tools/rmapi_namespace_launcher.py` (real mode) all require root. In the report's runs
this sequence ran from a one-shot systemd service ordered before the display manager.
Save the `cuda_smoke.py` script from this report as `cuda_smoke.py` in the checkout root first, then
set and export `BDF` and `FIRMWARE` inside the root shell before running the block (for example
`BDF=0000:01:00.0 FIRMWARE=/path/to/gsp_tu10x.bin; export BDF FIRMWARE`), because entering the root
shell with `sudo` can strip variables exported by the caller. `BDF` is the card's PCI address
(`0000:01:00.0` for the reported CMP 50HX, e.g. from `lspci -Dnn -d 10de:` before the stock driver
is unloaded); it is validated at the top of the block, exported to its child probes and used for
`pci_target`, both unbind paths, the launcher `--bdf`, the information path and manual recovery.

```text
# full validation gate before any hardware run (docs/GPU_BRINGUP_GUIDE.md section 3). It is not
# strictly offline: it includes the live control check (tools/run_live_control.py), which loads
# and unloads nvidia_rs with an empty pci_target. NV_RS_SKIP_LIVE=0 keeps that check enabled.
NV_RS_SKIP_LIVE=0 sh tools/validate_all.sh || exit 1
# build (per arm: master f0d31766, or f0d31766 + merge of #1858 head 17b6178b)
LLVM=1 make modules || exit 1
python3 tools/check_kernel_module.py || exit 1
# firmware source path (checked here, before any service is stopped or module unloaded)
FIRMWARE="${FIRMWARE:?set FIRMWARE to the extracted 580.178.04 gsp_tu10x.bin}"
# GPU PCI address: identify it before the stock driver is unloaded (the reported CMP 50HX is
# 0000:01:00.0, e.g. from `lspci -Dnn -d 10de:`), then use the same BDF everywhere below:
# pci_target, both unbind paths, the launcher --bdf, the information path and recovery.
BDF="${BDF:?set BDF to the GPU PCI address, e.g. 0000:01:00.0}"
case "$BDF" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
    *) echo "BDF must look like 0000:01:00.0 (got: $BDF)" >&2; exit 1 ;;
esac
export BDF
# validate the firmware source before touching anything: readable file, the report's 580.178.04
# gsp_tu10x.bin SHA-256, and no silent overwrite of a different existing file at the destination
FW_DST=/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin
[ -f "$FIRMWARE" ] || { echo "FIRMWARE is not a readable file: $FIRMWARE" >&2; exit 1; }
if [ "$(sha256sum "$FIRMWARE" | awk '{print $1}')" != "369602eb3c63a398c0532052317938389a3d29e0f5660179dd15b47cda177df2" ]; then
    echo "FIRMWARE is not the 580.178.04 gsp_tu10x.bin from the report (sha256 mismatch); not starting" >&2
    exit 1
fi
if { [ -e "$FW_DST" ] || [ -L "$FW_DST" ]; } && ! cmp -s "$FIRMWARE" "$FW_DST"; then
    echo "refusing to overwrite existing $FW_DST (file or symlink) with different contents; move it away first" >&2
    exit 1
fi
# kernel firmware loader search order: firmware_class.path (if set), updates/<release>,
# updates/, <release>/, lib/firmware. Every candidate the kernel could select must be the same
# 580.178.04 image; refuse if any existing candidate differs from FIRMWARE.
FW_REL=nvidia/580.178.04/gsp_tu10x.bin
fw_candidates=()
if [ -r /sys/module/firmware_class/parameters/path ]; then
    fw_path=$(cat /sys/module/firmware_class/parameters/path 2>/dev/null)
    [ -n "$fw_path" ] && fw_candidates+=("${fw_path%/}/$FW_REL")
fi
fw_candidates+=("/lib/firmware/updates/$(uname -r)/$FW_REL" "/lib/firmware/updates/$FW_REL" \
    "/lib/firmware/$(uname -r)/$FW_REL" "/lib/firmware/$FW_REL")
for cand in "${fw_candidates[@]}"; do
    if [ -e "$cand" ] || [ -L "$cand" ]; then
        if ! cmp -s "$FIRMWARE" "$cand"; then
            echo "kernel firmware search would select $cand, which differs from FIRMWARE; refusing" >&2
            exit 1
        fi
    fi
done

# 1. stop the GPU services and verify no holders before touching the modules
#    (docs/GPU_BRINGUP_GUIDE.md section 1); record which of them were active so
#    they are restarted after the test or any aborted swap
active_services=()
for svc in display-manager nvidia-persistenced; do
    systemctl is-active --quiet "$svc" && active_services+=("$svc")
done
restore_services() {
    local svc fail=0
    for svc in "${active_services[@]}"; do
        systemctl start "$svc" || { echo "warning: could not restart $svc" >&2; fail=1; }
    done
    return "$fail"
}
# udev_frozen=1 means the system-wide exec queue may be stopped: it is raised before
# stop-exec-queue and cleared only by a successful start-exec-queue. thaw_udev reports a
# failed restart and leaves the flag set so the operator is told to restart the queue by hand.
udev_frozen=0
thaw_udev() {
    if [ "$udev_frozen" -eq 1 ]; then
        if udevadm control --start-exec-queue; then
            udev_frozen=0
        else
            echo "warning: udev queue restart failed; run 'udevadm control --start-exec-queue' manually" >&2
            return 1
        fi
    fi
    return 0
}
# Handoff phase tracked for the signal handler: stock_unloaded=1 is raised before the stock
# `rmmod` (the whole chain is reloaded on recovery, a no-op for still-loaded modules),
# nvrs_loaded=1 before `insmod nvidia_rs`, and probing_started=1 before the first probe can
# open the device.
stock_unloaded=0
nvrs_loaded=0
probing_started=0
stock_mods=()
# Reload only the stock modules recorded as loaded before the handoff, in load order
# (reverse of the recorded unload order); -1 when none were recorded.
restore_stock() {
    local i m fail=0
    for ((i = ${#stock_mods[@]} - 1; i >= 0; i--)); do
        m=${stock_mods[i]}
        modprobe "$m" || { echo "warning: modprobe $m failed" >&2; fail=1; }
    done
    return "$fail"
}
fw_stage=""
# Keep the stage as an ownership reference until cleanup. The identity check is not atomic
# with removal, so another process must not replace FW_DST concurrently with cleanup.
cleanup_firmware() {
    if [ -n "$fw_stage" ]; then
        if [ ! -L "$FW_DST" ] && [ "$FW_DST" -ef "$fw_stage" ]; then
            rm -f "$FW_DST"
        fi
        rm -f "$fw_stage"
        fw_stage=""
    fi
    return 0
}
on_interrupt() {
    echo "interrupted; restoring the state recorded so far" >&2
    if [ "$probing_started" -eq 0 ]; then
        # No probe has opened the device: put the stock modules back BEFORE thawing udev,
        # unbinding and removing nvidia_rs first if its insmod may have run.
        if [ "$nvrs_loaded" -eq 1 ]; then
            if [ -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ]; then
                echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind \
                    || echo "warning: unbind failed during interrupt recovery" >&2
            fi
            rmmod nvidia_rs || echo "warning: rmmod nvidia_rs failed during interrupt recovery" >&2
            nvrs_loaded=0
        fi
        if [ "$stock_unloaded" -eq 1 ]; then
            restore_stock || echo "stock restore incomplete; check lsmod" >&2
            stock_unloaded=0
        fi
        thaw_udev || true
        cleanup_firmware
        restore_services || true
    else
        # A probe may still be running or stuck in D state: never unbind automatically here,
        # and do not restart the GPU-facing services (they could open the device again,
        # docs/GPU_BRINGUP_GUIDE.md stop rule) - only thaw udev and leave them for the
        # operator to start after recovery.
        thaw_udev || true
        cleanup_firmware
        if [ "${#active_services[@]}" -gt 0 ]; then
            echo "GPU services left stopped (${active_services[*]}); start them after recovery: systemctl start ${active_services[*]}" >&2
        fi
    fi
    exit 130
}
saved_trap_int=$(trap -p INT)
saved_trap_term=$(trap -p TERM)
saved_trap_hup=$(trap -p HUP)
restore_traps() {
    if [ -n "$saved_trap_int" ]; then eval "$saved_trap_int"; else trap - INT; fi
    if [ -n "$saved_trap_term" ]; then eval "$saved_trap_term"; else trap - TERM; fi
    if [ -n "$saved_trap_hup" ]; then eval "$saved_trap_hup"; else trap - HUP; fi
}
trap on_interrupt INT TERM HUP
for svc in "${active_services[@]}"; do
    if ! systemctl stop "$svc"; then
        echo "could not stop active service $svc; not unloading" >&2
        restore_services
        exit 1
    fi
done
nodes=()
for node in /dev/nvidia* /dev/dri/card* /dev/dri/renderD*; do
    [ -e "$node" ] && nodes+=("$node")
done
[ "${#nodes[@]}" -gt 0 ] || { echo "no GPU nodes found; not unloading" >&2; restore_services; exit 1; }
fuser_err=$(mktemp)
holders=$(fuser "${nodes[@]}" 2>"$fuser_err"); fuser_rc=$?
if [ -n "$holders" ]; then
    echo "GPU holders still present: $holders" >&2
    cat "$fuser_err" >&2
    rm -f "$fuser_err"
    restore_services
    exit 1
fi
if [ -s "$fuser_err" ] || { [ "$fuser_rc" -ne 0 ] && [ "$fuser_rc" -ne 1 ]; }; then
    cat "$fuser_err" >&2
    rm -f "$fuser_err"
    echo "fuser failed (rc=$fuser_rc); holder check unverified, not unloading" >&2
    restore_services
    exit 1
fi
rm -f "$fuser_err"
# fuser exit 1 also covers some fatal errors: confirm the probe sees a file we hold ourselves
probe=$(mktemp); exec 8>"$probe"
fuser -s "$probe" >/dev/null 2>&1 || { rm -f "$probe"; echo "fuser probe failed; not unloading" >&2; restore_services; exit 1; }
exec 8>&-; rm -f "$probe"

# 2. firmware from the matching 580.178.04 userspace package
#    (gsp_tu10x.bin in the 580.178.04 driver .run / distro package; FIRMWARE points at the
#    extracted copy and was validated - filename, sha256, destination - before step 1). Install
#    only when the destination is absent; an identical existing file is kept and a different one
#    was refused above, so no pre-existing firmware is overwritten. A file created here is
#    removed again by cleanup_firmware on every exit path.
if [ ! -e "$FW_DST" ] && [ ! -L "$FW_DST" ]; then
    mkdir -p "${FW_DST%/*}" || { restore_services; exit 1; }
    # Defer signals until the exclusively created stage path has been recorded. The
    # mktemp child ignores INT/TERM/HUP (SIG_IGN survives exec), so a process-group
    # signal cannot create the stage file after its name would have been lost.
    fw_pending=0
    trap 'fw_pending=1' INT TERM HUP
    fw_stage=$( (trap '' INT TERM HUP; mktemp "${FW_DST}.tmp.XXXXXXXXXX") )
    trap on_interrupt INT TERM HUP
    if [ "$fw_pending" -eq 1 ]; then on_interrupt; fi
    [ -n "$fw_stage" ] || { restore_services; exit 1; }
    cat "$FIRMWARE" > "$fw_stage" && chmod 0644 "$fw_stage" \
        || { cleanup_firmware; restore_services; exit 1; }
    if [ -d "$FW_DST" ]; then
        cleanup_firmware
        echo "refusing: $FW_DST is a directory" >&2
        restore_services
        exit 1
    fi
    if ln -T "$fw_stage" "$FW_DST" 2>/dev/null; then
        : # Keep the stage until cleanup so its inode identifies our link.
    else
        cleanup_firmware
        if [ -d "$FW_DST" ]; then
            echo "refusing: $FW_DST is a directory" >&2
            restore_services
            exit 1
        elif [ -e "$FW_DST" ] || [ -L "$FW_DST" ]; then
            if cmp -s "$FIRMWARE" "$FW_DST"; then
                echo "$FW_DST appeared concurrently with identical contents; leaving it in place" >&2
            else
                echo "refusing: $FW_DST appeared concurrently with different contents; not using it" >&2
                restore_services
                exit 1
            fi
        else
            echo "could not create $FW_DST" >&2
            restore_services
            exit 1
        fi
    fi
elif cmp -s "$FIRMWARE" "$FW_DST"; then
    echo "$FW_DST already present with identical contents; leaving it in place" >&2
else
    echo "refusing: $FW_DST exists with different contents" >&2
    restore_services
    exit 1
fi

# 3. drain and freeze udev's exec queue; abort the swap if either step fails, and abort if rmmod fails
#    udev_frozen is raised before stop-exec-queue so an interrupt in that window still thaws the
#    queue, and stock_unloaded is raised before rmmod so the handler reloads the whole stock chain.
udev_frozen=1
if ! udevadm settle --timeout=10 || ! udevadm control --stop-exec-queue; then
    echo "udev handoff failed; not unloading anything" >&2
    thaw_udev || true
    cleanup_firmware
    restore_services
    exit 1
fi
# record and remove only the NVIDIA stock modules that are actually loaded (nvidia_uvm /
# nvidia_drm are optional in a headless setup); a failed or partial rmmod reloads exactly
# the recorded modules via restore_stock. The udev queue is already frozen here: if rmmod
# has not returned within about 15 s, treat it as a stop signal (docs/GPU_BRINGUP_GUIDE.md,
# "Recorded unload failure") - do not retry the unload; from a separate console run
# `udevadm control --start-exec-queue`, keep that console open and power cycle the host.
stock_mods=()
for m in nvidia_uvm nvidia_drm nvidia_modeset nvidia; do
    [ -d "/sys/module/$m" ] && stock_mods+=("$m")
done
# Print the recovery values before the handoff: these shell variables do not exist in a
# separate console, so copy this line into the operator's log for D-state recovery.
echo "recovery: BDF=$BDF stock_mods=${stock_mods[*]}" >&2
if [ "${#stock_mods[@]}" -gt 0 ]; then
    stock_unloaded=1
    if ! rmmod "${stock_mods[@]}"; then
        echo "rmmod failed; not loading nvidia_rs" >&2
        restore_stock || echo "stock restore incomplete; check lsmod before retrying" >&2
        stock_unloaded=0
        thaw_udev || true
        cleanup_firmware
        restore_services
        exit 1
    fi
fi

# 4. insmod the module built by `make modules` (output in kernel-open/); a failed load
#    restores the stock modules and restarts the udev queue before any device is opened
nvrs_loaded=1
insmod kernel-open/nvidia_rs.ko pci_target=$BDF ga10x_gsp=1 gsp_abi=580 runtime_engines=1 unlock_ada_tensor=1 || {
    rc=$?
    echo "insmod nvidia_rs failed (rc=$rc); restoring stock" >&2
    restore_stock || echo "stock restore incomplete; check lsmod" >&2
    stock_unloaded=0
    nvrs_loaded=0
    thaw_udev || true
    cleanup_firmware
    restore_services
    exit 1
}

# 5. teardown and restore (also used when a probe returns a normal failure); every step is
#    checked, thaw_udev reports a failed queue restart, and the services recorded in step 1
#    are restarted
teardown_restore() {
    cleanup_firmware
    if [ -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ]; then
        if ! echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind; then
            echo "unbind failed; nvidia_rs still loaded" >&2
            thaw_udev || true
            restore_services || true
            return 1
        fi
    else
        echo "BDF $BDF is not bound to nvidia_rs; skipping unbind and restoring stock" >&2
    fi
    if ! rmmod nvidia_rs; then
        echo "rmmod nvidia_rs failed; stock not restored" >&2
        thaw_udev || true
        restore_services || true
        return 1
    fi
    nvrs_loaded=0
    stock_unloaded=1
    if ! restore_stock; then
        echo "stock restore failed" >&2
        thaw_udev || true
        restore_services || true
        return 1
    fi
    stock_unloaded=0
    if ! thaw_udev; then
        restore_services || true
        return 1
    fi
    restore_services
}

# 6. first open boots GSP-RM and runs bar1_identity; each probe is bounded (SIGTERM at
#    20 s, then a process-group SIGKILL 5 s later). A completed, non-timeout failure tears
#    down nvidia_rs and restores stock. A timeout (rc 124) or kill-after status (rc 137)
#    does NOT prove the probe exited: without --foreground, timeout signals the whole
#    group, and a probe can still be alive or stuck in D state. On those statuses the block
#    stops probing, only thaws udev and leaves the GPU-facing services stopped and
#    nvidia_rs loaded for the separate-console recovery noted below (no automatic unbind,
#    no service restart while the probe may still be stuck).
probe() {
    probing_started=1
    timeout -k 5 20 "$@"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        probing_started=0
        return 0
    fi
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
        echo "probe timed out or was killed (rc=$rc): $*; stopping probes; the probe may still be running, so no automatic unbind: see the D-state recovery note" >&2
        thaw_udev || true
        cleanup_firmware
        if [ "${#active_services[@]}" -gt 0 ]; then
            echo "GPU services left stopped (${active_services[*]}); start them after recovery: systemctl start ${active_services[*]}" >&2
        fi
        exit 1
    fi
    echo "probe failed (rc=$rc): $*; stopping probes and restoring stock" >&2
    probing_started=0
    teardown_restore || echo "teardown after probe failure was incomplete; check lsmod and the D-state note" >&2
    exit 1
}
probe bash -c 'exec 9</dev/nvidia-rs-rmapi-gpu0 && { echo "session open ok"; cat /proc/driver/nvidia/gpus/$BDF/information; }'
probe python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- nvidia-smi -L
probe python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- nvidia-smi --query-gpu=name,memory.total,driver_version --format=csv
# rm_issue_rate is the report's local helper binary (not in this tree): put it on PATH or
# substitute its path; the report invoked it as `rm_issue_rate 0`
probe python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- rm_issue_rate 0
probe python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=$BDF -- python3 cuda_smoke.py

# 7. every probe has returned: clear the active-probe state so an interrupt arriving before or
#    during teardown restores stock (the handler unbinds and removes nvidia_rs if its insmod
#    may have run - a repeated unbind may print a warning, a stock modprobe is a no-op for
#    loaded modules - then reloads the stock chain, thaws udev and restarts services).
#    teardown checks every step: unbind, rmmod and the stock restore abort the block on failure;
#    the operator shell's previous INT/TERM/HUP traps are restored when the block completes.
probing_started=0
if ! teardown_restore; then
    restore_traps
    exit 1
fi
restore_traps
```

On the bare-master arm (`f0d31766`) the first `probe` fails with the documented `EINVAL` (-22), so
the block restores stock and exits before the later probes. To capture each userspace-facing
failure separately (`nvidia-smi -L`, `--query-gpu`, `rm_issue_rate 0`, `cuda_smoke.py`), repeat the
complete block from its top once per attempt, keeping only the selected `probe` line in step 6: a
fresh shell re-records the active services, re-validates `BDF`/firmware, redefines the helpers and
runs steps 1-7 for that one probe. Each `insmod` starts a fresh GSP-RM boot that fails at
`bar1_identity` with `EINVAL` and a clean stop, and the teardown restores stock for the next
attempt. Do not continue past an error other than that expected `EINVAL` or past a timeout.

If a probe is stuck in uninterruptible kernel sleep (D state), `timeout -k` cannot reap it either,
and its exit status does not prove it is gone. That is why a timeout or kill-after status (rc 124/137)
does not trigger an automatic unbind or a service restart: the block only thaws the udev queue,
leaves the GPU-facing services stopped (they could open the device again, docs/GPU_BRINGUP_GUIDE.md
stop rule) and leaves `nvidia_rs` loaded. Before the handoff the block prints
`recovery: BDF=<bdf> stock_mods=<modules>` — copy that line into the operator's log, because these
shell variables do not exist in a separate console. Recover from a separate console: set `BDF=<bdf>`
from that line, unbind the device with `echo "$BDF" > /sys/bus/pci/drivers/nvidia_rs/unbind`, then
`rmmod nvidia_rs`, or reboot. After either, run `udevadm control --start-exec-queue` (system-wide),
restore the printed stock modules with `modprobe` in reverse of the printed (unload) order, and start
the stopped GPU services (`systemctl start <services>` printed when the probe stopped).
Note that while an RMAPI open is stuck in D state the unbind itself blocks: removal reaches
`nv_rs_rmapi_node_gpu_remove`, which waits uninterruptibly for the open's runtime start-user count
(kernel-open/nvidia/pci_driver.c:330 -> rmapi_node.c:12695), so that unbind cannot be interrupted from
the same shell - prefer a reboot from a separate console in that case.

The CUDA smoke script used for the report (`cuda_smoke.py`, an untracked local helper; run from the same
directory as the launcher above):

```python
#!/usr/bin/env python3
"""Minimal CUDA smoke for nvdriver bring-up: init, enumerate, name, total mem, create/destroy context."""
import ctypes
import sys

lib = ctypes.CDLL("libcuda.so.1")


def ck(rc, what):
    print(f"{what}: rc={rc}")
    if rc != 0:
        sys.exit(1)


ck(lib.cuInit(0), "cuInit")
count = ctypes.c_int()
ck(lib.cuDeviceGetCount(ctypes.byref(count)), "cuDeviceGetCount")
print("count:", count.value)
if count.value < 1:
    sys.exit(1)
dev = ctypes.c_int()
ck(lib.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet")
name = ctypes.create_string_buffer(256)
ck(lib.cuDeviceGetName(name, 256, dev), "cuDeviceGetName")
print("name:", name.value.decode(errors="replace"))
mem = ctypes.c_size_t()
ck(lib.cuDeviceTotalMem_v2(ctypes.byref(mem), dev), "cuDeviceTotalMem_v2")
print("total_mem:", mem.value)
ctx = ctypes.c_void_p()
ck(lib.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev), "cuCtxCreate_v2")
print("ctx:", hex(ctx.value or 0))
ck(lib.cuCtxDestroy_v2(ctx), "cuCtxDestroy_v2")
print("CUDA_SMOKE_OK")
```

### Stability and stress `[O]`

On the same boot the parity suite ran three times in a row: all three returned `passed: true` with
byte-identical JSON (24 scalar digests plus `kernel_digests`). The in-tree multi-thread stress/leak
test (`tools/cuda_mt_stress_parity.c`, built `cc -O2 -Wall -Wextra -pthread -I tools … -ldl`) then
returned `passed: true` with the **exact same JSON as stock `620.85.02`** on this card: 4 threads ×
16 concurrent iterations, cross-thread produce/consume, 8 context create/destroy cycles
(`mt_stress_ok`, `prod_cons_ok`, `ctx_cycle_ok`; digests `0x16dc13a30080f2a5`, `0x17c2f21b48f05737`,
`0x8561b5bcad0439f9`, `0xd8a46f722fa58fc7`, `0x8c24730fa796c2bd`, `0x740ed3bd70222325`).
Teardown was clean and stock restored with the unlock intact.

### nvidia-smi telemetry `[O]`

A `/sys/class/hwmon/hwmon6` device named `nvdriver` appears under #1858 (stock has no nvidia hwmon).
`nvidia-smi`, `nvidia-smi -L` and `nvidia-smi -q` (342 vs stock 272 lines) all return rc=0; the
plain header reads `0% 44C P0 ERR! / 225W | 0MiB / 10240MiB | 7% Default`.
Working fields: UUID/VBIOS/part number (`1E09-100-A1`), PCIe link, FB 10240 MiB (Reserved 351 MiB;
stock 438 MiB with desktop clients), BAR1 64 MiB, current Graphics/SM 1920 MHz, Video 1785 MHz,
Memory 7000 MHz, utilization, power limits Current/Default 225 W, Min 100 W, Max 225 W, fan 0 %,
GSP firmware 580.178.04.
Against stock `-q` (captured with desktop clients present; Used/Free/utilization/current clocks are
not like-for-like) these nvdriver fields return `Invalid Argument` or `N/A`: GPU Current Temp
(45.53 C), GPU Current/Max Temp, GPU Shutdown Temp (94 C), Memory Max Operating Temp,
Instantaneous Power Draw (52.79 W), Requested Power Limit (225 W), Max Clocks Graphics/SM/Memory/
Video (2100/2100/7001/1950 MHz), GPU Uptime (498 s), and Requested/Enforced Profiles.
`Addressing Mode` is `None` (stock `HMM`, the F-016 `pageable_memory_access` difference);
`Module Power Readings` report `5001/20/5001 W` default/min/max where stock has `N/A`; ECC reads
`0/0/No` where stock reads `N/A` (ECC disabled).

### Limitations

- One copy of the hardware: one boot on the bare-master arm and two boots on the #1858 arm (first: bring-up, `nvidia-smi`, CUDA smoke; second: CUDA Parity Suite with the stock reference, stability/stress and telemetry); no benchmark timings were taken (reachability smoke only: session open, `nvidia-smi`, `rm_issue_rate`, CUDA context create/destroy).
- Arm B was the unmodified #1858 head merged onto `f0d31766`, not a merged-master build; the master delta since `5f5be83e` is CI/docs/security only.
- The compute speed-select unlock is an external pre-boot change (EFI executable); without it the card's stock compute rate is 1/32 and the CUDA arm of this report does not apply.
- `rm_issue_rate`'s `gpu_info` (`0x1f`) and `fifo_device_info` (`0x1b`, 0 entries) replies were not reachable on bare master and are not addressed by #1858.
- On the #1858 arm, `pageable_memory_access` is reported `0` where stock reports `1`, and `total_mem` is 87 MiB above stock; all CUDA Parity Suite digests are equal.
- The boot harness is a local one-shot systemd service; `cuda_smoke.py` (contents above) and `rm_issue_rate` are untracked local helper binaries and neither is part of the tree.
