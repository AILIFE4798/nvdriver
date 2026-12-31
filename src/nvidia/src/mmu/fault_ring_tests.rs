extern crate std;
use super::*;
use std::{vec, vec::Vec};
#[derive(Debug)]
struct Memory {
    packets: [Packet; 3],
    log: Vec<(u8, u32)>,
    fail: Option<u8>,
}
impl Memory {
    fn new() -> Self {
        Self {
            packets: [Packet([1, 2, 3, 4, 5, 6, 7, 0x8000_0000]); 3],
            log: Vec::new(),
            fail: None,
        }
    }
    fn event(&mut self, kind: u8, index: u32) -> Result<(), NvStatus> {
        self.log.push((kind, index));
        if self.fail == Some(kind) {
            Err(NvStatus(0x55))
        } else {
            Ok(())
        }
    }
}
impl Backing for Memory {
    fn entries(&self) -> u32 {
        3
    }
    fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
        self.event(0, 0)
    }
    fn header(&mut self, i: u32) -> Result<u32, NvStatus> {
        self.event(1, i)?;
        Ok(self.packets[i as usize].0[7])
    }
    fn acquire_payload(&mut self, i: u32) -> Result<(), NvStatus> {
        self.event(2, i)
    }
    fn packet(&mut self, i: u32) -> Result<Packet, NvStatus> {
        self.event(3, i)?;
        Ok(self.packets[i as usize])
    }
    fn clear_packet(&mut self, i: u32) -> Result<(), NvStatus> {
        self.event(4, i)?;
        self.packets[i as usize] = Packet::default();
        Ok(())
    }
    fn release_writes(&mut self) -> Result<(), NvStatus> {
        self.event(5, 0)
    }
    fn publish_get(&mut self, i: u32) -> Result<(), NvStatus> {
        self.event(6, i)
    }
}
struct Handler {
    packets: Vec<Packet>,
    notify: Vec<bool>,
    fail: bool,
}
impl Handler {
    fn new() -> Self {
        Self {
            packets: Vec::new(),
            notify: Vec::new(),
            fail: false,
        }
    }
}
impl Deferred for Handler {
    fn handle(&mut self, p: &Packet) -> Result<(), NvStatus> {
        self.packets.push(*p);
        if self.fail {
            Err(NvStatus(0x40))
        } else {
            Ok(())
        }
    }
    fn notify(&mut self, b: bool) -> Result<(), NvStatus> {
        self.notify.push(b);
        Ok(())
    }
}
fn ring<const N: usize>(memory: Memory, get: u32) -> Ring<Memory, N> {
    Ring::new(memory, RuntimeVariant::PfMonolithic, false, get, 17).unwrap()
}
#[test]
fn wrapped_transfer_orders_copy_clear_fences_pending_and_get() {
    let mut memory = Memory::new();
    memory.packets[1] = Packet::default();
    let mut r = ring::<4>(memory, 2);
    assert_eq!(r.copy_nonpolling(), Ok(2));
    assert_eq!(r.cached_get(), 1);
    assert_eq!(r.epoch.load(Ordering::Acquire), 18);
    assert!(r.pending());
    assert_eq!(
        r.backing.log,
        vec![
            (0, 0),
            (1, 2),
            (2, 2),
            (3, 2),
            (1, 0),
            (2, 0),
            (3, 0),
            (1, 1),
            (4, 2),
            (4, 0),
            (5, 0),
            (5, 0),
            (6, 1)
        ]
    );
    let mut handler = Handler::new();
    assert_eq!(r.process(&mut handler), Ok(()));
    assert_eq!(handler.packets.len(), 2);
    assert_eq!(handler.notify, vec![true]);
    assert_eq!(r.queued(), 0);
    assert_eq!(r.copy_nonpolling(), Ok(0));
    assert_eq!(r.backing.log.last(), Some(&(6, 1)));
    assert_eq!(r.process(&mut handler), Ok(()));
    assert_eq!(handler.notify, vec![true, false]);
}
#[test]
fn copy_failure_retains_shadow_and_hw_without_restarting() {
    let mut r = ring::<1>(Memory::new(), 0);
    assert_eq!(r.copy_nonpolling(), Err(Error::ShadowFull));
    assert_eq!(r.queued(), 1);
    assert_eq!(r.cached_get(), 0);
    assert_eq!(r.phase(), Phase::Failed);
    assert!(r.backing.packets.iter().all(Packet::valid));
    assert!(!r.pending());
    assert_eq!(r.copy_nonpolling(), Err(Error::Busy));
    assert_eq!(r.process(&mut Handler::new()), Err(Error::Busy));
}
#[test]
fn backend_errors_never_publish_success_or_release_owned_packet_state() {
    for fail in 0..=6 {
        let mut memory = Memory::new();
        memory.packets[1] = Packet::default();
        memory.fail = Some(fail);
        let mut r = ring::<4>(memory, 0);
        assert_eq!(r.copy_nonpolling(), Err(Error::Backend(NvStatus(0x55))));
        assert_eq!(r.cached_get(), 0);
        assert_eq!(r.phase(), Phase::Failed);
        assert_eq!(r.process(&mut Handler::new()), Err(Error::Busy));
        if fail >= 4 {
            assert_eq!(r.queued(), 1);
        }
        if fail == 6 {
            assert!(r.pending());
            assert!(!r.backing.packets[0].valid());
        }
    }
}
#[test]
fn handler_error_retains_failed_packet_and_does_not_notify_or_claim_drain() {
    let mut r = ring::<4>(Memory::new(), 0);
    assert_eq!(r.copy_nonpolling(), Ok(3));
    let mut handler = Handler::new();
    handler.fail = true;
    assert_eq!(r.process(&mut handler), Err(Error::Backend(NvStatus(0x40))));
    assert!(r.failed_packet().unwrap().valid());
    assert_eq!(r.queued(), 2);
    assert!(handler.notify.is_empty());
    handler.fail = false;
    assert_eq!(r.process(&mut handler), Err(Error::FailedPacket));
    assert_eq!(handler.packets.len(), 1);
}
#[test]
fn unsupported_route_returns_backing_without_claiming_an_empty_ring() {
    for (variant, client) in [
        (RuntimeVariant::PfMonolithic, true),
        (RuntimeVariant::PfKernelOnly, false),
    ] {
        let (error, memory) = match Ring::<_, 4>::new(Memory::new(), variant, client, 0, 0) {
            Err(e) => e,
            Ok(_) => panic!("unsupported route admitted"),
        };
        assert_eq!(error, Error::Unsupported);
        assert!(memory.log.is_empty());
    }
}

#[path = "fault_deferred_vectors.rs"]
mod original;
#[test]
fn original_deferred_status_remaining_queue_and_notification_vectors() {
    struct OracleHandler {
        calls: usize,
        fail_at: usize,
        notify_error: u32,
        notifications: usize,
    }
    impl Deferred for OracleHandler {
        fn handle(&mut self, _: &Packet) -> Result<(), NvStatus> {
            self.calls += 1;
            if self.calls == self.fail_at {
                Err(NvStatus(0x40))
            } else {
                Ok(())
            }
        }
        fn notify(&mut self, _: bool) -> Result<(), NvStatus> {
            self.notifications += 1;
            if self.notify_error == 0 {
                Ok(())
            } else {
                Err(NvStatus(self.notify_error))
            }
        }
    }
    for &(count, fail_at, notify_error, status, remaining, notified) in original::VECTORS {
        let mut memory = Memory::new();
        for packet in &mut memory.packets[count..] {
            *packet = Packet::default();
        }
        let mut r = ring::<4>(memory, 0);
        assert_eq!(r.copy_nonpolling(), Ok(count as u32));
        let mut handler = OracleHandler {
            calls: 0,
            fail_at,
            notify_error,
            notifications: 0,
        };
        let actual = r.process(&mut handler);
        assert_eq!(
            actual,
            if status == 0 {
                Ok(())
            } else {
                Err(Error::Backend(NvStatus(status)))
            }
        );
        assert_eq!(r.queued(), remaining);
        assert_eq!(handler.notifications != 0, notified);
        assert_eq!(r.failed_packet().is_some(), fail_at != 0);
    }
}
