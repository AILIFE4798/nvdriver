use super::*;
#[test]
fn decode_rejects_unknown_fault_types_and_retains_replayable_flags() {
    let policy = AddressPolicy::new(OorArchitecture::X86_64, 48, 1 << 49).unwrap();
    let packet = Packet([0x12345300, 0, 0x80000000, 0x12348000, 1, 2, 511, 0xe204068e]);
    let parsed = Parsed::decode(&packet, policy, RuntimeVariant::PfMonolithic).unwrap();
    assert_eq!(parsed.instance_aperture, 3);
    assert_eq!(parsed.flags, 15);
    assert_eq!(parsed.fault_type, 14);
    assert_eq!(parsed.exception().0[7], 511);
    assert_eq!(
        Parsed::decode(
            &Packet([0, 0, 0, 0, 0, 0, 0, 31]),
            policy,
            RuntimeVariant::PfMonolithic
        ),
        Err(NvStatus::INVALID_ARGUMENT)
    );
}
#[path = "fault_decode_vectors.rs"]
mod original;
#[test]
fn original_parser_instruction_fields_and_canonicalization_match() {
    for &(architecture, cpu, maxva, words, status, expected) in original::VECTORS {
        let arch = match architecture {
            0 => OorArchitecture::X86_64,
            1 => OorArchitecture::Ppc64Le,
            2 => OorArchitecture::Arm,
            3 => OorArchitecture::Aarch64,
            _ => unreachable!(),
        };
        let policy = AddressPolicy::new(arch, cpu, maxva).unwrap();
        match Parsed::decode(&Packet(words), policy, RuntimeVariant::PfMonolithic) {
            Ok(parsed) => {
                assert_eq!(status, 0);
                let bytes = parsed.defined_bytes();
                assert_eq!(bytes[..56], expected[..56]);
                assert_eq!(bytes[56] & 15, expected[56] & 15);
            }
            Err(error) => assert_eq!(error.0, status),
        }
    }
}
#[derive(Debug, Default)]
struct ActionLog {
    service_status: u32,
    poison: bool,
    poison_status: u32,
    exception: Option<Exception>,
    service_calls: usize,
    poison_calls: usize,
    notify_calls: usize,
    notification_error: u32,
}
impl Actions for ActionLog {
    fn record_exception(&mut self, _: &Parsed, e: &Exception) -> Result<(), NvStatus> {
        self.exception = Some(*e);
        Ok(())
    }
    fn service(&mut self, _: &Parsed, _: &Exception) -> Result<(), NvStatus> {
        self.service_calls += 1;
        if self.service_status == 0 {
            Ok(())
        } else {
            Err(NvStatus(self.service_status))
        }
    }
    fn poison_enabled(&mut self) -> Result<bool, NvStatus> {
        Ok(self.poison)
    }
    fn poison_event(&mut self, id: u32, location: u32) -> Result<(), NvStatus> {
        assert_eq!((id, location), (10, 0));
        self.poison_calls += 1;
        if self.poison_status == 0 {
            Ok(())
        } else {
            Err(NvStatus(self.poison_status))
        }
    }
    fn notify(&mut self, _: bool) -> Result<(), NvStatus> {
        self.notify_calls += 1;
        if self.notification_error == 0 {
            Ok(())
        } else {
            Err(NvStatus(self.notification_error))
        }
    }
}
#[test]
fn original_handler_exception_bytes_and_poison_status_precedence_match() {
    for &(words, service_status, poison, poison_status, status, exception) in original::HANDLERS {
        let actions = ActionLog {
            service_status,
            poison,
            poison_status,
            ..ActionLog::default()
        };
        let policy = AddressPolicy::new(OorArchitecture::X86_64, 48, 1 << 49).unwrap();
        let mut deferred =
            SelectedDeferred::new(actions, policy, RuntimeVariant::PfMonolithic).unwrap();
        assert_eq!(
            deferred.handle(&Packet(words)),
            if status == 0 {
                Ok(())
            } else {
                Err(NvStatus(status))
            }
        );
        let invalid = words[7] & 31 > 15;
        assert_eq!(deferred.actions.service_calls, usize::from(!invalid));
        if !invalid {
            assert_eq!(deferred.actions.exception, Some(Exception(exception)));
        }
        assert_eq!(
            deferred.actions.poison_calls,
            usize::from(words[7] & 31 == 14 && poison)
        );
        if service_status != 0 && !invalid {
            assert_eq!(
                deferred.progress().service_error,
                Some(NvStatus(service_status))
            );
        }
        assert_eq!(deferred.actions.notify_calls, 0);
    }
}
#[test]
fn ring_retains_failed_selected_handler_and_blocks_duplicate_recovery() {
    use super::super::fault_ring::{Backing, Error, Ring};
    struct Memory {
        packet: Packet,
    }
    impl Backing for Memory {
        fn entries(&self) -> u32 {
            1
        }
        fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn header(&mut self, _: u32) -> Result<u32, NvStatus> {
            Ok(self.packet.0[7])
        }
        fn acquire_payload(&mut self, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }
        fn packet(&mut self, _: u32) -> Result<Packet, NvStatus> {
            Ok(self.packet)
        }
        fn clear_packet(&mut self, _: u32) -> Result<(), NvStatus> {
            self.packet = Packet::default();
            Ok(())
        }
        fn release_writes(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn publish_get(&mut self, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }
    }
    let packet = Packet([0x12345200, 0, 0x80000000, 0xdead8000, 1, 2, 7, 0x8000000e]);
    let mut ring =
        match Ring::<_, 2>::new(Memory { packet }, RuntimeVariant::PfMonolithic, false, 0, 0) {
            Ok(r) => r,
            Err(_) => panic!("valid"),
        };
    let policy = AddressPolicy::new(OorArchitecture::X86_64, 48, 1 << 49).unwrap();
    let actions = ActionLog {
        service_status: 0x40,
        poison: true,
        ..ActionLog::default()
    };
    let mut deferred =
        SelectedDeferred::new(actions, policy, RuntimeVariant::PfMonolithic).unwrap();
    assert_eq!(ring.copy_nonpolling(), Ok(1));
    assert_eq!(
        ring.process(&mut deferred),
        Err(Error::Backend(NvStatus(0x40)))
    );
    assert_eq!(ring.failed_packet(), Some(&packet));
    assert_eq!(deferred.actions.poison_calls, 1);
    assert_eq!(deferred.actions.notify_calls, 0);
    assert_eq!(ring.process(&mut deferred), Err(Error::FailedPacket));
    assert_eq!(deferred.actions.service_calls, 1);
}
