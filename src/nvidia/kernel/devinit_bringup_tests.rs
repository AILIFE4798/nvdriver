// In-crate tests need local callbacks to reach private gp104_runtime_vram; Cargo integration-test fixtures are separate crates.
use super::*;
use crate::gpu::{self, ProbeInfo};
use core::{ffi::c_void, mem::MaybeUninit};
use std::sync::atomic::{AtomicBool, Ordering};

unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(pci: *mut c_void) -> i32;
    fn fixture_pci_remove(pci: *mut c_void);
    fn fixture_mmio_enable();
    fn fixture_mmio_disable();
    fn fixture_mmio_set(offset: u64, value: u32);
    fn fixture_mmio_fail_read(offset: u64);
    fn fixture_mmio_fail_read_again(offset: u64);
    fn fixture_mmio_writes() -> u32;
}

struct Owner {
    storage: *mut MaybeUninit<gpu::KernelGpu>,
    pci: *mut c_void,
}

unsafe extern "C" fn destroy(raw: *mut c_void) {
    // SAFETY: nv_rs_gpu_release_driver invokes this after the operation guard is dropped.
    unsafe {
        let owner = Box::from_raw(raw.cast::<Owner>());
        assert_eq!(fixture_pci_close(owner.pci), 0);
        drop(Box::from_raw(owner.storage));
    }
}

unsafe extern "C" fn retry(_: *mut c_void) {
    panic!("unexpected cleanup retry")
}
static LOCKED: AtomicBool = AtomicBool::new(false);
unsafe extern "C" fn lock(_: *mut c_void) -> i32 {
    assert!(!LOCKED.swap(true, Ordering::AcqRel));
    0
}
unsafe extern "C" fn unlock(_: *mut c_void) {
    assert!(LOCKED.swap(false, Ordering::AcqRel));
}
fn mmio_writes() -> u32 {
    // SAFETY: the fixture accessor only reads its test-local write counter.
    unsafe { fixture_mmio_writes() }
}
fn mmio_set(offset: u64, value: u32) {
    // SAFETY: the fixture accessor mutates only its isolated test register map.
    unsafe { fixture_mmio_set(offset, value) }
}
fn fail_fixture_read(offset: u64) {
    // SAFETY: the fixture accessor configures a read failure in its isolated test register map.
    unsafe { fixture_mmio_fail_read_again(offset) }
}

struct Fixture {
    pci: *mut c_void,
    raw: *mut gpu::KernelGpu,
}
impl Fixture {
    fn new(device: u16, state: DevinitProgress, posted: u32, unreadable: bool) -> Self {
        // SAFETY: the fixture owns a fresh PCI object and pinned GPU storage for this test.
        unsafe {
            let boot_family = match device {
                0x1c03 => 0x1360_0000,
                0x1c81 | 0x1cb3 => 0x1370_0000,
                0x1d01 => 0x1380_0000,
                _ => 0x1340_0000,
            };
            let boot0 = boot_family | 0xa1;
            let boot42 = boot_family;
            fixture_mmio_enable();
            fixture_mmio_set(0, boot0);
            fixture_mmio_set(0x2240c, posted);
            fixture_mmio_set(0x100ce0, 0x209);
            fixture_mmio_set(0x1140, 0x8c00_01fe);
            fixture_mmio_set(0x122310, 0x800);
            fixture_mmio_set(0x12232c, 0x800);
            fixture_mmio_set(0x1100, 0);
            fixture_mmio_set(0x9084, 0);
            if unreadable {
                fixture_mmio_fail_read(0x2240c);
            }
            let pci = fixture_pci_create();
            assert!(!pci.is_null());
            let storage = Box::into_raw(Box::new(MaybeUninit::<gpu::KernelGpu>::uninit()));
            let owner = Box::into_raw(Box::new(Owner { storage, pci }));
            let subdevice = if device == 0x1bb3 { 0x11d8 } else { 0 };
            let info = ProbeInfo {
                vendor: 0x10de,
                device,
                subvendor: 0x10de,
                subdevice,
                boot0,
                boot1: 0,
                boot42,
            };
            assert_eq!(
                gpu::nv_rs_gpu_prepare_owned(
                    pci,
                    &info,
                    storage.cast(),
                    owner.cast(),
                    Some(destroy),
                    Some(retry),
                    Some(lock),
                    Some(unlock)
                ),
                0,
                "device={device:#x}"
            );
            let raw = storage.cast::<gpu::KernelGpu>();
            let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
            // SAFETY: `lease` holds the owner alive while the operation mutex is acquired.
            let guard = lease.lock_register_io().unwrap();
            guard.devinit_progress().set(state);
            drop(guard);
            drop(lease);
            Self { pci, raw }
        }
    }
    fn run(&self, device: u16, allow: bool) -> Result<Option<u64>, i32> {
        // SAFETY: the test fixture retains the driver's base reference and this call is serialized.
        unsafe {
            let lease = gpu::GpuLease::acquire_pinned(self.raw).unwrap();
            let mut guard = lease.lock_register_io().unwrap();
            let chip = match device {
                0x1b06 => nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp102,
                0x1c03 => nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp106,
                0x1c81 | 0x1cb3 => nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp107,
                0x1d01 => nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp108,
                _ => nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104,
            };
            let result = gp104_runtime_vram(
                &mut guard,
                chip,
                device,
                allow,
                &Err(crate::firmware_pack::Error::Request(-123)),
            );
            drop(guard);
            drop(lease);
            result
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: no leases remain; removal consumes the fixture's base reference once.
        unsafe {
            gpu::nv_rs_gpu_mark_removed(self.raw);
            fixture_pci_remove(self.pci);
            gpu::nv_rs_gpu_release_driver(self.raw);
            fixture_mmio_disable();
        }
    }
}

#[test]
fn option_admitted_warm_posted_marker_falls_back_without_writes() {
    for device in [0x1b82, 0x1c03, 0x1c81, 0x1d01] {
        for state in [DevinitProgress::Fresh, DevinitProgress::Idle] {
            let fixture = Fixture::new(device, state, 2, false);
            mmio_set(0x1140, 0);
            mmio_set(0x122310, 0);
            mmio_set(0x12232c, 0);
            assert_eq!(mmio_writes(), 0);
            assert_eq!(fixture.run(device, false), Ok(None), "device={device:#x}");
            assert_eq!(mmio_writes(), 0, "device={device:#x}");
            let result = fixture.run(device, true);
            // The caller's ordinary geometry probe remains after this decision.
            assert_eq!(mmio_writes(), 0, "device={device:#x}");
            assert_eq!(result, Ok(None), "device={device:#x}");
            // A later identity-read fault also cannot add an earlier failure for a warm board.
            fail_fixture_read(0);
            assert_eq!(fixture.run(device, true), Ok(None), "device={device:#x}");
            assert_eq!(mmio_writes(), 0, "device={device:#x}");
        }
    }
}

#[test]
fn option_admitted_unreadable_marker_falls_back_without_writes() {
    for device in [0x1b82, 0x1c03, 0x1c81, 0x1d01] {
        for state in [DevinitProgress::Fresh, DevinitProgress::Idle] {
            let fixture = Fixture::new(device, state, 0, true);
            fail_fixture_read(0);
            assert_eq!(fixture.run(device, false), Ok(None), "device={device:#x}");
            assert_eq!(mmio_writes(), 0, "device={device:#x}");
            assert_eq!(fixture.run(device, true), Ok(None), "device={device:#x}");
            assert_eq!(mmio_writes(), 0, "device={device:#x}");
        }
    }
}

#[test]
fn clear_marker_still_enters_cold_attempt() {
    for device in [0x1b82, 0x1c03, 0x1c81, 0x1d01] {
        for state in [DevinitProgress::Fresh, DevinitProgress::Idle] {
            let fixture = Fixture::new(device, state, 0, false);
            assert_eq!(fixture.run(device, false), Ok(None), "device={device:#x}");
            assert_eq!(fixture.run(device, true), Err(-123), "device={device:#x}");
        }
    }
}

#[test]
fn launched_board_retries_even_with_posted_marker_and_retained_dma_refuses() {
    let retry = Fixture::new(0x1c81, DevinitProgress::LaunchIncomplete, 2, false);
    assert_eq!(retry.run(0x1c81, true), Err(-123));
    let pending = Fixture::new(0x1c81, DevinitProgress::BusPending, 2, false);
    assert!(pending.run(0x1c81, true).is_ok());
    assert!(mmio_writes() > 0);
    let retained = Fixture::new(0x1c81, DevinitProgress::DmaRetained, 2, false);
    assert_eq!(retained.run(0x1c81, true), Err(-5));
}

#[test]
fn verified_models_ignore_option_for_all_states_and_markers() {
    for device in [0x1bb3, 0x1b81, 0x1cb3] {
        for state in [
            DevinitProgress::Fresh,
            DevinitProgress::Idle,
            DevinitProgress::LaunchIncomplete,
            DevinitProgress::BusPending,
            DevinitProgress::DmaRetained,
        ] {
            for (posted, unreadable) in [(0, false), (2, false), (0, true)] {
                let a = Fixture::new(device, state, posted, unreadable);
                let off = a.run(device, false);
                let off_writes = mmio_writes();
                drop(a);
                let b = Fixture::new(device, state, posted, unreadable);
                let on = b.run(device, true);
                let on_writes = mmio_writes();
                assert_eq!(
                    (on, on_writes),
                    (off, off_writes),
                    "device={device:#x} posted={posted} unreadable={unreadable}"
                );
            }
        }
    }
}
