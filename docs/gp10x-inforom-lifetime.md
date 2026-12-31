# Pascal InfoROM mount lifetime

This record derives the lifetime rule that nvdriver's Pascal InfoROM slot follows. Evidence tags
keep stock static analysis [D] separate from nvdriver source reading and inference [I]. No
hardware run is part of this record.

## Stock rule [D]

In NVIDIA 580.178.04, `OBJINFOROM` is the GPU child at `GPU+0x22e0`, class `0xe1639`.
`_nv037356rm` (`PreInitLocked`, `0x068e2bd0`) first checks its mount pointer at `+0x660`.
An existing pointer returns success without locating or rebuilding the filesystem. On a new
mount, the method stores the successfully constructed filesystem pointer and clears it, after
calling teardown methods `+0x48` and `+0x50`, if either subsequent initialization step fails.
`_nv037357rm` (`PreUnload`, `0x068e2d50`) does not clear `+0x660`; ordinary unload/load keeps
the mount. `_nv037342rm` (`StateDestroy`, `0x068e31e0`) calls the filesystem destroy/teardown
methods and clears `+0x660`. These methods establish retry on a new `PreInitLocked` after a
failed mount, persistence across ordinary unload/load, and retirement at object destruction.

Stock class and child-list evidence applies this shared rule to GP100, GP102, GP104, GP106,
GP107 and GP108. P100 (`10de:15f8`) uses a distinct acquisition scan in nvdriver, but the shared
slot ownership/publication lifetime is the same; this does not establish scan or control
answer parity with a stock mounted filesystem. Stock SPI flag/device construction failures
are deliberately outside this change.

## DCB version fault-word gate [D/I]

The DCB version gate reads the legacy DCB pointer at image offset `0x36`, then uses the version
byte to decide whether to mount the InfoROM. Stock's `_nv021800rm` reads image+`0x36` into
OBJVBIOS+`0x514`; `_nv000063rm` reads image+offset, `_nv000055rm` stores the byte at
OBJVBIOS+`0x510`/`0x17c`, and `_nv000059rm` compares the version with `0x3f` before the InfoROM
SPI path. The existing call-site REA summary is in `src/nvidia/kernel/rmapi_inforom.rs` above
`mount_ri_block_fs`.

In nvdriver, `PciPromRegs::read32` returns the raw BAR0 `readl` value when the PCI access
returns success; transport/removal/range failures return `Err`, but the read itself does not
classify a returned PRI or bus-loss word. The DCB pointer read formerly used
`Reader::read(0x36, 2)`: that formatted accessor performs one raw read at `PROM_BASE+0x34`,
then shifts by 16 and masks to 16 bits. A word `0xbadf_0000` therefore became the in-range
pointer `0xbadf`. The reader could then fetch an ordinary, valid-looking version byte from ROM
at that address; the later version-word check could not detect the earlier transient pointer
fault. The corrected `rom_dcb::inforom_version` reads the containing pointer word directly at
image offset `0x34`, classifies it before extracting the high 16 bits, and returns `Ok(None)` on
fault. It applies the same pre-narrowing check to the full word containing the version byte.
The existing `gpu::bar0_poll::is_pri_fault_word` recognizes `0xffff_ffff` and
`0xbad0_0000..=0xbadf_ffff`. Both checks keep the same `Reader`, aligned raw read, bound, and
propagated errors as before. This is an nvdriver fail-closed check for its MMIO aperture read.
It does not claim that stock's CPU image reader returns MMIO fault words or that stock
classifies those words in the same way.

The regression calls the production `rom_prom::Reader` and `inforom_version` decision for all
four `dcb_offset & 3` alignments, with valid versions and faulted version words. It separately
injects a fault only for the raw pointer word `PROM_BASE+0x34`, with a real image byte `0x42` at
the resulting in-range pointer `0xbadf`; it expects `Ok(None)`. At unchanged `ab97303f0`, the
test fails for the intended reason: the pointer fault is narrowed, and the later valid byte is
admitted as `Ok(Some(0x42))`. The corrected code passes the pointer case, all four alignment
cases, and the end-of-word bound control. The test does not execute `PciPromRegs` on a GPU; real
PROM aperture behavior remains unobserved here.

## nvdriver lifetime and synchronization [D/I]

The slot claim, publication and release functions, the `RI` mount and their tests are in
`src/nvidia/kernel/rmapi_inforom.rs`. The slot storage, `refresh_flash_inforom` (GV100) and the
two activation paths that call them are in `src/nvidia/kernel/rmapi_node.rs`.

`activate_legacy_runtime` in `src/nvidia/kernel/rmapi_node.rs` is called by the legacy worker
in `adapter_start.rs`. The worker holds `nv_rs_rm_api_lock`. It also holds the RMAPI node lock
for the facts, the PROM and ACPI reads, and the PBL step (#2388). Only the private InfoROM read
runs without the node lock: the worker releases the lock before it and takes it again after it
(`read_legacy_inforom`, with the values that `seed_legacy_inforom` copied under the lock).
PCI removal can delete the facts row in that interval. `run_without_node_lock` therefore compares
the registration generation (`GpuTable::instance_gen`) before and after it. If the row is gone, or
is another registration with the same GPU ID, the worker ends the activation with `-ENODEV`. It
then publishes no reading of this device, records no PBL pages from the shared scan scratch and
does not register the GPU with UVM. `deactivate_runtime` stops the engine that this activation made.
The steps after the second locked section find the row by GPU ID, as before #1771. The slot
helper takes the node lock to check for a cached entry, drops it while reading into private
storage, then takes it once to validate the row and PCI function, copy a complete record into a
stable slot, and publish `facts.gp100_inforom`. The node-lock order is API lock then node lock.
RM control dispatch borrows `GpuFacts.gp100_inforom` under the node lock, so it cannot observe
the record while that locked copy/publication is in progress.

`nv_rs_rmapi_node_gpu_remove` in `kernel-open/nvidia/rmapi_node.c` removes facts under the node
lock, unlocks to drain outstanding work and stop/join the runtime owner, then reacquires the
node lock to call `nv_rs_rmapi_gpu_inforom_remove`. The call passes the PCI function; the Rust
owner pair is `(gpu_id, function)` because `gpu_id` omits the function. Slot retirement follows
worker quiescence and rechecks that pair. Normal runtime stop/resume is not removal and keeps
the successful slot. A failed first read claims no slot, so a later activation can retry.
Same-function replacement cannot register until the PCI driver's old `.remove` returns and
joins its worker: Linux 6.12 serializes probe and release with the device-driver lock
(`linux-source-6.12/drivers/base/dd.c:1293-1295,1320-1364,1367-1376`), and the PCI bus calls
the driver's synchronous remove callback at `pci-driver.c:469-488` (line 483). This is a
source-based serialization argument, not a host test. A different admitted PCI function at
the same slot can alias the ID in code: the PCI ID table admits all NVIDIA display functions
(`nv_rs_ids` in `kernel-open/nvidia/pci_driver.c`), probe records `PCI_FUNC(pdev->devfn)`
(`nv_rs_rmapi_node_gpu_add_owned` in `kernel-open/nvidia/rmapi_node.c`), and
`gpuGenerate32BitId` omits the function from the ID (`nv_rs_rmapi_gpu_add` in
`src/nvidia/kernel/rmapi_node.rs`). No such board topology is established.

The firmware/facts phase, BIOS triple, power limits, PBL ledger and cache handling retain
upstream master behavior and ordering. The PBL retired-page step follows the InfoROM slot
operation and may fail; BIOS publication occurs only after PBL apply succeeds. The mount
remains cached after a later PBL failure, as it did in the base activation path.

The Tesla P40 clock tables (`TESLA_CLOCKS`) share that slot and owner pair: the clock read
claims the same index as the card's InfoROM, whichever of the two is read first, and a second
activation keeps both records. A clock read that fails publishes no reference and releases a
slot it just claimed unless the slot already holds this card's InfoROM; removal releases both
records after the worker is joined.

GV100 (#2513) uses the same slot table and owner pair, but not the reuse rule. Its activation
(`refresh_flash_inforom`) holds the node lock, drops the published reference, reads the flash again
and publishes the new record. If there is no file system, or a read fails, it releases the slot.
Only a failed read in the last step, for the `EEN` object (#2533), keeps the rest of the record.
GPU removal releases the slot in the same way as for Pascal.

## Reach and validation limits

The Rust branch is the shared `arch == 0x130` path, covering GP10x and the existing P100
magic scan. It does not add the `RI` mount to GV100, Maxwell, NVGI nonzero-base images or another
family. Host tests exercise the slot decision with injected readers, including a synthetic P100
PROM image; they do not execute `activate_legacy_runtime`, real PCI BAR reads, PROM/ACPI reads,
the RI mount on hardware, PBL hardware access, or a concurrent kernel control reader. Thus the
claim that the private InfoROM read is outside the node lock is structural from the call placement
and the reached helper lock-state test; no host test executes the production reads. A host test
runs `run_without_node_lock` with a removal, a same-function replacement and an other-function
replacement during the unlocked section. Hardware runs posted on the pull request (#1771) cover the
first `RI` mount, the unbind and the release of the slot on GP102, GP104 and GP106. The reuse of a
slot by a second activation, the P100 scan and GV100 have no hardware run of this change.
