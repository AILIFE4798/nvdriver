# Field report: memory and core overclock on a Quadro RTX 6000 (TU102) without flashing

Status: **observed on physical silicon, 2026-12-23**, one card in a VFIO guest, then
that card and a second one on a bare-metal host. The clocks were raised under NVIDIA's open
**620.73.04** kernel modules with a small patch, **not** under `nvidia_rs.ko`: nvdriver boots TU102 with 580 GSP-RM, which
cannot take a VBIOS from the host.

- CUDA memory clock **6500 → 7900 MHz**, read bandwidth **598 → 727 GB/s** (+21 %), no data errors in about 65 s of checked load.
- 8100 MHz passed a 5 s check. At 8200 MHz GSP-RM stopped answering; a PCI function reset brought the card back.
- The core range opens the same way: +200 MHz gave no wrong results, alone or with the memory at 7900 MHz; +275 MHz did.
- Two cards on one host, CUDA in P0: 8100 MHz with core +200 passed 60-75 s of mixed load on each. Core +250 failed on both, 8400 MHz gave memory errors on both.
- Nothing is written to the card. Loading a driver without the override brings the stock limits back.

Evidence tags: `[O]` observed on this card, `[A]` read from source or images, not tested on its own.

## Why the normal ways do not work

| Tried with stock 580.178.04 | Result `[O]` |
|---|---|
| `nvmlDeviceGetMemClkMinMaxVfOffset` | 0..0 |
| `0x2080d031` (clock domains SET_CONTROL), +50 MHz memory | refused by GSP-RM, status `0x3f`; 0 is accepted |
| Registry key `RMEnableOverclockingAllPstates` | no change |

The limit is data in the VBIOS. The clocks table (BIT token `C`, version 2, pointer at `+8`; here at `0x7530`) has a signed
minimum and maximum offset for each programmable clock. GeForce Turing boards mostly have
-1000..3000 table MHz for memory `[A]` (survey in [nvidia-vbios-vix-editor](https://github.com/Panchovix/nvidia-vbios-vix-editor));
this Quadro (VBIOS 90.02.4A.00.02) has 0..0. GSP-RM reads its VBIOS from the card, but firmware from 615 on also accepts an
image from the kernel driver, through `vbiosOverrideArgs` (address, size) in `GSP_ARGUMENTS_CACHED` `[A]`. So the way in is a
copy of the card's own VBIOS with a wider range, passed at driver load.

## How it is done

Examples use the PCI address `0000:01:00.0`.

### 1. Read the VBIOS

With no driver bound, read 1 MiB from BAR0 at `0x300000`, 32 bits at a time, twice, and compare. The `rom` file in sysfs is
not enough: it ends after the EFI image (131,584 bytes here) and lacks NVIDIA's private images. Keep the original file.

### 2. Make the edited copy

```
python3 tools/vbios_clock_offset_range.py card.rom                                 # shows the ranges
python3 tools/vbios_clock_offset_range.py card.rom override.bin --mem -1000 3000
```

The output is the first image chain (326,144 bytes here; GSP-RM accepts up to 512 KiB). Five bytes differ from the original:

| Offset | Old | New | Meaning |
|---|---|---|---|
| `0x7552`-`0x7553` | `00 00` | `18 fc` | minimum, -1000 |
| `0x7554`-`0x7555` | `00 00` | `b8 0b` | maximum, 3000 |
| `0xf1ff` | `90` | `b9` | checksum of the legacy image |

Power limits are not touched.

**Do not flash the copy.** It is meant only to be passed at driver load; a flashed image that the card rejects can
leave it unusable.

### 3. Build the modules

1. Source: NVIDIA/open-gpu-kernel-modules, tag `620.73.04`.
2. Patch: `patches/615-vbios-override-per-gpu.patch` from
   [nvidia-linux-vbios-vix-loader](https://github.com/Panchovix/nvidia-linux-vbios-vix-loader) (the patch is under the MIT
   license). It reads the image through `RegistryBinaryFilePerDevice`, checks it, and passes it to GSP-RM.
3. On 620.73.04 one hunk does not apply. Add its line by hand in `src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c`, after
   `#include "gpu/gsp/kernel_gsp.h"`: `#include "gpu/gsp/vbios_override_image.h"`.
4. The two messages of the patch are not printed in a release build. Replace their `NV_PRINTF(LEVEL_..., "vbios_override` by
   `portDbgPrintf("NVRM: vbios_override` to see them.
5. `make modules`. The GSP firmware and userspace (`libcuda`, `libnvidia-ml`, `nvidia-smi`) have to be 620.73.04 too.

### 4. Load them with the copy

```
mkdir -p /lib/firmware/nvidia/vbios-oc && cp override.bin /lib/firmware/nvidia/vbios-oc/
insmod kernel-open/nvidia.ko \
  NVreg_RegistryDwordsPerDevice="pci=0000:01:00.0;RmLinuxVbiosOverride=2;RmLinuxVbiosOverrideSize=326144" \
  NVreg_RegistryBinaryFilePerDevice="pci=0000:01:00.0;RmLinuxVbiosOverrideImage=vbios-oc/override.bin"
nvidia-smi -pm 1        # first, or the next setting is lost
nvidia-smi -pl 220      # this card's cooler; use your own limit
insmod kernel-open/nvidia-uvm.ko
```

The kernel log has to say `vbios_override: GPU 0000:01:00 selected: 326144 bytes from offset 0x0 staged for GSP`.
That line only says that the image was handed over. The proof is the range NVML reports: -2000..6000 instead of 0..0 `[O]`.

### 5. Set the offset

`nvmlDeviceSetMemClkVfOffset(device, 2800)`. NVML counts in transfer rate, so 2800 raises `clocks.mem` by 1400 MHz.
The offset applies to every P-state: CUDA runs in P2 (6500 MHz stock), so P0 (7000 MHz stock) becomes 8400 MHz.

## Results `[O]`

Memory only, core offset 0, power limit 220 W. The test fills 24.4 GB with values that depend on address and pass, and compares every word on the GPU;
bandwidth is from the comparing reads. It found an error planted on purpose in each session.

| NVML offset | `clocks.mem` in CUDA | Read | Load | Errors | GPU |
|---|---|---|---|---|---|
| 0 | 6500 MHz | 598 GB/s | 4 s | 0 | 52 °C |
| 800 | 6900 MHz | 636 GB/s | 4 s | 0 | 56 °C |
| 1200 | 7100 MHz | 654 GB/s | 4 s | 0 | 59 °C |
| 2000 | 7500 MHz | 691 GB/s | 5 s | 0 | 63 °C |
| 2400 | 7700 MHz | 709 GB/s | 5 s | 0 | 67 °C |
| **2800** | **7901 MHz** | **727 GB/s** | **40 s, then 25 s** | **0** | **74 °C** |
| 3000 | 8000 MHz | 736 GB/s | 5 s | 0 | 71 °C |
| 3200 | 8100 MHz | 745 GB/s | 5 s | 0 | 72 °C |
| 3400 | - | - | - | GSP-RM timeout (Xid 119) at `cuCtxCreate` | - |

- 2800 also passed six program starts in a row. The failure at 3400 came at a program start.
- With the core capped at 1440 MHz (`-lgc 300,1440`) the bandwidth at 2800 was the same, 726 GB/s.
- With an unmodified copy, or one with other fields changed, the range stayed 0..0, so the range edit is what opens it.

The project's safety rules forbid this reset on the shared host `geodd03`. After the failure the card did not start again until its function was reset. With all NVIDIA modules unloaded:
`echo 1 > /sys/bus/pci/devices/0000:01:00.0/reset`.

## Core clock `[O]`

The GPC row of the same table is 0..0 too, so this needs another copy with both ranges:

```
python3 tools/vbios_clock_offset_range.py card.rom override-both.bin --gpc -1000 1000 --mem -1000 3000
```

Unload the modules, then repeat step 4 with this file. After that `nvmlDeviceSetGpcClkVfOffset` accepts offsets. It counts in core MHz and shifts the voltage/frequency curve, so the voltage limits stay.

The test repeats chaotic FP32 and FP64 maps with integer work, 589,824 threads, and compares every result with a reference
from the same session at offset 0. "Light" runs 512 threads, where the clock is highest. It found a planted error in each session.

| Core offset | Power limit | Heavy load | Light load | Wrong results | Speed, heavy |
|---|---|---|---|---|---|
| 0 | 220 W | 1950 MHz | 1965 MHz | 0 | 5.04 runs/s |
| 100 | 220 W | 2010 MHz | 2040 MHz | 0 | 5.17 |
| 200 | 220 W | 2055 MHz | 2130 MHz | 0 | 5.34 |
| 200 | 260 W | 2115 MHz | 2115 MHz | 0 | 5.47 |
| 250 | 260 W | 2145 MHz | 2160 MHz | 0 | 5.53 |
| 275 | 260 W | 2190 MHz | - | **26 in the first run** | - |

Each load ran 3 s, so +250 is where it still ran, not a recommendation. The clocks are single readings.

Both together, core +200 and memory 2800, in one session that started with stock clocks:

| Load | Result |
|---|---|
| Calculation, 220 W | 5.19 runs/s, stock 4.85 (+7 %), 0 wrong |
| Memory, 220 W | 728.5 GB/s, stock 598.2 (+22 %), 0 errors |
| Both at once for about 20 s, 260 W | 0 wrong, 0 errors, 77 °C |
| Light load for 5 s, 260 W, and five program starts | 0 wrong, all started |

## Two cards, installed permanently `[O]`

Two Quadro RTX 6000 with the same VBIOS version, on the host itself, both at 260 W. This driver build also has a separate local change that keeps
CUDA in P0 (7000 MHz stock, not 6500). **The same NVML offset therefore gives a higher clock than in the tables above**, so
compare `clocks.mem`, not offsets.

| NVML offset | `clocks.mem` in CUDA | Card A, read | Card B, read | Memory errors A / B |
|---|---|---|---|---|
| 0 | 7000 MHz | 646 GB/s | 646 GB/s | 0 / 0 |
| 2000 | 8000 MHz | 739 GB/s | 738 GB/s | 0 / 0 |
| 2400 | 8200 MHz | 757 GB/s | 757 GB/s | 0 / 0 |
| 2800 | 8400 MHz | 775 GB/s | 775 GB/s | **7 / 1** |

These steps ran for a few seconds each. Both cards now use offset 2200 (8100 MHz) with core +200:

| | Card A | Card B (weaker cooler) |
|---|---|---|
| Calculation, heavy load | 5.48 runs/s, stock 4.86 | 5.33 runs/s, stock 4.83 |
| Memory and calculation at once, about 30 s | 0 errors, 0 wrong, 67 °C | 0 errors, 0 wrong, 87 °C, core clock drops |

A longer test followed, with card B at 230 W and memory and calculation running at once:

| Memory / core | Card A | Card B |
|---|---|---|
| 8100 / +200 | passed, 60 s | passed, 75 s |
| 8200 / +200 | **1 wrong calculation** in a 60 s run | passed, 60 s |
| 8100 / +250 | **program crashed** (Xid 13) in a 35 s run | **1 wrong calculation** in 2 s |
| 8200 / +250 | **1 memory error** in a 35 s run | **4 memory errors** in 4 s |

So the +250 that ran for 3 s in the core table above is not stable, and +200 leaves less than 50 MHz of margin. +150 was about 2 % slower
than +200 in the calculation test. Another test overlapped on card A during its +250 runs, so those two results are less certain.

To keep it over driver loads:

1. Add the patch to the DKMS source of the open modules, so that each new kernel gets a patched build. It was built for three
   7.0 kernels.
2. Put the two `NVreg_Registry...` options of step 4 into a file in `/etc/modprobe.d/`. For several cards, join the entries with `;`:
   `"pci=0000:01:00.0;RmLinuxVbiosOverride=2;...;pci=0000:02:00.0;RmLinuxVbiosOverride=2;..."`.
   If the initramfs loads the NVIDIA modules, put that file and the copy that it names
   (for example `/lib/firmware/nvidia/vbios-oc/override-both.bin`) into the initramfs under the same path, and rebuild it.
   Early boot otherwise loads the driver without the copy.
3. Let a service set offsets and power limits at each start. Here LACT does it (`gpu_clock_offsets`, `mem_clock_offsets`, `power_cap`).

When the modules were exchanged on the running host, an RTX 4090 in the same machine did not start with the new ones
(`unexpected WPR2 already up`). A PCI function reset of that card, with all NVIDIA modules unloaded, fixed it.

## Also seen

The VBIOS also has a factory memory offset (entry A1 of the factory clock record). Set to +100 MHz together with the wider
range, the card reported 7101 and 6601 MHz as supported memory clocks before any NVML call. With the range left at 0..0 the
same edit changed nothing.

## Not tested

- Hours of load, real applications, tensor cores, RT cores and graphics under a core offset, ECC on (it is off here), other boards.
- A restart of the host with the permanent setup.
- A 5 s run says little about stability: 8000 and 8100 MHz are where it still ran, not a recommendation.
- `nvidia_rs.ko` with the override. Its 615 and 620 profiles know the field (`args.vbiosOverrideArgs`), but nothing fills it.

A core or memory clock that is too high can corrupt data without a message. Raise the offset in small steps, check the data, and stay
clearly below the first failure.
