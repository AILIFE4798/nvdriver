use super::{fault_ring::*, linux_dma::LinuxDma, *};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{registers::RegisterIo, RuntimeVariant},
    mmu::fault_ring::{Backing, Phase, Ring},
};
use std::{cell::RefCell, rc::Rc};
unsafe extern "C" {
    fn fixture_fault_produce(index: u32, packet: *const u32) -> i32;
    fn fixture_fault_word(index: u32, word: u32, value: *mut u32) -> i32;
    fn fixture_dma_acquires() -> u32;
    fn fixture_dma_releases() -> u32;
}
#[derive(Default)]
struct Calls {
    writes: Vec<(u32, u32)>,
    drops: usize,
    fail: bool,
}
struct Io(Rc<RefCell<Calls>>);
impl Drop for Io {
    fn drop(&mut self) {
        self.0.borrow_mut().drops += 1;
    }
}
impl RegisterIo for Io {
    fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
        panic!("unexpected read")
    }
    fn write32(&mut self, o: u32, v: u32) -> Result<(), NvStatus> {
        let mut calls = self.0.borrow_mut();
        calls.writes.push((o, v));
        if calls.fail {
            Err(NvStatus(0x55))
        } else {
            Ok(())
        }
    }
}
fn owner(pci: *mut c_void, entries: u32) -> LinuxFaultRing<Gv100Registers<Io>> {
    let backend = unsafe { LinuxDma::from_owned_pci(pci, 40) }.unwrap();
    match LinuxFaultRing::prepare(backend, entries) {
        Ok(x) => x,
        Err(_) => panic!("prepare"),
    }
}
fn activate(owner: &mut LinuxFaultRing<Gv100Registers<Io>>, calls: Rc<RefCell<Calls>>) {
    let registers = match Gv100Registers::new(Io(calls), 0x200, RuntimeVariant::PfMonolithic) {
        Ok(x) => x,
        Err(_) => panic!("registers"),
    };
    assert!(unsafe { owner.activate(registers) }.is_ok());
}
fn produce(index: u32, tag: u32) {
    let packet = [tag, 2, 3, 4, 5, 6, 7, 0x80000008];
    assert_eq!(unsafe { fixture_fault_produce(index, packet.as_ptr()) }, 0);
}
#[test]
fn actual_coherent_ring_transfer_wrap_clear_and_explicit_teardown() {
    let _lock = OS_MOCK_LOCK.lock().unwrap();
    let pci = unsafe { fixture_pci_create() };
    let calls = Rc::new(RefCell::new(Calls::default()));
    let mut owner = owner(pci, 4);
    assert_eq!(owner.dma_address().unwrap() & 4095, 0);
    assert!(owner.header(0).is_err());
    produce(3, 0x33);
    produce(0, 0x44);
    activate(&mut owner, calls.clone());
    assert!(owner.packet(3).is_err());
    assert!(owner.acquire_payload(3).is_err());
    let acquire = unsafe { fixture_dma_acquires() };
    let release = unsafe { fixture_dma_releases() };
    let mut ring = match Ring::<_, 4>::new(owner, RuntimeVariant::PfMonolithic, false, 3, 9) {
        Ok(r) => r,
        Err(_) => panic!("ring"),
    };
    assert_eq!(ring.copy_nonpolling(), Ok(2));
    assert_eq!(ring.cached_get(), 1);
    assert_eq!(calls.borrow().writes, [(0x10102c, 1)]);
    assert!(unsafe { fixture_dma_acquires() } > acquire);
    assert_eq!(unsafe { fixture_dma_releases() }, release + 2);
    for index in [3, 0] {
        for word in 0..8 {
            let mut value = 99;
            assert_eq!(unsafe { fixture_fault_word(index, word, &mut value) }, 0);
            assert_eq!(value, 0);
        }
    }
    let (mut owner, packets) = ring.into_retained_parts();
    assert_eq!(packets.phase, Phase::Idle);
    assert_eq!(packets.generation, 10);
    assert_eq!(packets.queued(), 2);
    assert_eq!(packets.queued_packet(0).unwrap().0[0], 0x33);
    assert_eq!(packets.queued_packet(1).unwrap().0[0], 0x44);
    assert_eq!(
        owner.close_unpublished(),
        Err(super::fault_ring::Error::State)
    );
    let registers = unsafe { owner.close_after_quiescence() }.unwrap().unwrap();
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    assert_eq!(calls.borrow().drops, 0);
    drop(registers.into_io());
    assert_eq!(calls.borrow().drops, 1);
    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
}
#[test]
fn uncertain_get_and_close_failure_retain_packets_and_register_pins() {
    let _lock = OS_MOCK_LOCK.lock().unwrap();
    let pci = unsafe { fixture_pci_create() };
    let calls = Rc::new(RefCell::new(Calls {
        fail: true,
        ..Calls::default()
    }));
    let mut owner = owner(pci, 2);
    produce(0, 0x77);
    activate(&mut owner, calls.clone());
    let mut ring = match Ring::<_, 2>::new(owner, RuntimeVariant::PfMonolithic, false, 0, 0) {
        Ok(r) => r,
        Err(_) => panic!("ring"),
    };
    assert!(ring.copy_nonpolling().is_err());
    assert_eq!(ring.phase(), Phase::Failed);
    assert_eq!(ring.cached_get(), 0);
    assert_eq!(ring.queued(), 1);
    assert!(ring.copy_nonpolling().is_err());
    let (mut owner, packets) = ring.into_retained_parts();
    unsafe { fixture_fail_context_closes(1) };
    assert!(unsafe { owner.close_after_quiescence() }.is_err());
    assert_eq!(calls.borrow().drops, 0);
    assert_eq!(packets.queued_packet(0).unwrap().0[0], 0x77);
    let registers = unsafe { owner.close_after_quiescence() }.unwrap().unwrap();
    drop(registers);
    assert_eq!(calls.borrow().drops, 1);
    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
}
#[test]
fn removal_blocks_shared_access_but_allows_quiesced_cleanup() {
    let _lock = OS_MOCK_LOCK.lock().unwrap();
    let pci = unsafe { fixture_pci_create() };
    let calls = Rc::new(RefCell::new(Calls::default()));
    let mut owner = owner(pci, 2);
    produce(0, 0x66);
    activate(&mut owner, calls.clone());
    unsafe { fixture_pci_remove(pci) };
    assert!(owner.header(0).is_err());
    assert!(owner.clear_packet(0).is_err());
    assert!(calls.borrow().writes.is_empty());
    drop(unsafe { owner.close_after_quiescence() }.unwrap());
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
}
#[path = "fault_backing_vectors.rs"]
mod original;
#[test]
fn selected_get_words_match_whole_original_hal_instructions() {
    for &(delta, index, offset, word) in original::GET {
        let calls = Rc::new(RefCell::new(Calls::default()));
        let mut registers =
            match Gv100Registers::new(Io(calls.clone()), delta, RuntimeVariant::PfMonolithic) {
                Ok(r) => r,
                Err(_) => panic!("selected HAL"),
            };
        registers.clear_nonreplayable_interrupt().unwrap();
        assert!(calls.borrow().writes.is_empty());
        registers.publish_get(index).unwrap();
        assert_eq!(calls.borrow().writes, [(offset, word)]);
    }
    let calls = Rc::new(RefCell::new(Calls::default()));
    assert!(
        Gv100Registers::new(Io(calls.clone()), u32::MAX, RuntimeVariant::PfMonolithic).is_err()
    );
    assert!(Gv100Registers::new(Io(calls.clone()), 0, RuntimeVariant::PfKernelOnly).is_err());
    assert!(calls.borrow().writes.is_empty());
}
#[test]
fn unpublished_and_invalid_preparation_keep_explicit_cleanup_available() {
    let _lock = OS_MOCK_LOCK.lock().unwrap();
    let pci = unsafe { fixture_pci_create() };
    let backend = unsafe { LinuxDma::from_owned_pci(pci, 40) }.unwrap();
    let mut rejected = match LinuxFaultRing::<Gv100Registers<Io>>::prepare(backend, 0) {
        Err((super::fault_ring::Error::Invalid, owner)) => owner,
        _ => panic!("zero count accepted"),
    };
    rejected.close_unpublished().unwrap();
    let mut owner = owner(pci, 2);
    owner.close_unpublished().unwrap();
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
}
