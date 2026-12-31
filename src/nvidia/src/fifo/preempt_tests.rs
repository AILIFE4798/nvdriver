use super::*;
extern crate std;
use std::{cell::RefCell, collections::VecDeque, format, string::String, vec::Vec};

struct Registers<'a> {
    trace: &'a RefCell<Vec<String>>,
    pending: VecDeque<u32>,
    failed_write: bool,
}
impl RegisterIo for Registers<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.trace.borrow_mut().push(format!("r:{offset:x}"));
        Ok(self.pending.pop_front().unwrap())
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace
            .borrow_mut()
            .push(format!("w:{offset:x}:{value:x}"));
        if self.failed_write {
            return Err(NvStatus(0xffff));
        }
        Ok(())
    }
}

struct Owner<'a> {
    trace: &'a RefCell<Vec<String>>,
    statuses: VecDeque<u32>,
    restricted: bool,
}
impl Services for Owner<'_> {
    fn restricted(&mut self, _: u8) -> Result<bool, NvStatus> {
        self.trace.borrow_mut().push("lookup".into());
        Ok(self.restricted)
    }
    fn check_timeout(&mut self, line: u32) -> Result<ExecutedStatus, NvStatus> {
        self.trace.borrow_mut().push(format!("timeout:{line:x}"));
        Ok(ExecutedStatus::completed(NvStatus(
            self.statuses.pop_front().unwrap(),
        )))
    }
    fn service_recovery(&mut self, _: &mut dyn RegisterIo) -> Result<(), NvStatus> {
        self.trace.borrow_mut().push("recover".into());
        Ok(())
    }
    fn diagnostic(&mut self, event: Diagnostic) {
        self.trace.borrow_mut().push(
            match event {
                Diagnostic::Restricted(_) => "restricted",
                Diagnostic::TimedOut(_) => "expired",
            }
            .into(),
        );
    }
}

const POLICY: Policy = Policy {
    blocked_917: 0,
    lost_or_disabled_918: 0,
    blocked_926: 0,
    restriction_enabled_52f3: false,
    restriction_disabled_52f2: false,
};

#[test]
fn uncertain_write_blocks_reissue_and_polling() {
    let trace = RefCell::new(Vec::new());
    let mut io = Registers {
        trace: &trace,
        pending: [].into(),
        failed_write: true,
    };
    let mut owner = Owner {
        trace: &trace,
        statuses: [].into(),
        restricted: false,
    };
    let mut command = Request::new(4).ok().unwrap();
    assert_eq!(
        command.issue(&mut io, &POLICY, &mut owner),
        Err(NvStatus(0xffff))
    );
    assert_eq!(command.phase(), Phase::WriteUncertain);
    assert_eq!(
        command.issue(&mut io, &POLICY, &mut owner),
        Err(NvStatus(0x40))
    );
    assert_eq!(
        command.wait(&mut io, &mut owner, NonZeroU32::MIN),
        Err(NvStatus(0x40))
    );
    assert_eq!(trace.into_inner().join(" "), "w:2638:10");
}

#[test]
fn bounded_poll_can_resume_issued_request_without_another_write() {
    let trace = RefCell::new(Vec::new());
    let mut io = Registers {
        trace: &trace,
        pending: [16, 0].into(),
        failed_write: false,
    };
    let mut owner = Owner {
        trace: &trace,
        statuses: [0].into(),
        restricted: false,
    };
    let mut command = Request::new(4).ok().unwrap();
    assert_eq!(
        command
            .issue(&mut io, &POLICY, &mut owner)
            .unwrap()
            .status(),
        NvStatus::OK
    );
    assert_eq!(
        command.wait(&mut io, &mut owner, NonZeroU32::MIN),
        Ok(Wait::Pending)
    );
    assert_eq!(command.phase(), Phase::Issued);
    assert_eq!(
        command.wait(&mut io, &mut owner, NonZeroU32::MIN),
        Ok(Wait::Complete(ExecutedStatus::completed(NvStatus::OK)))
    );
    assert_eq!(command.phase(), Phase::Cleared);
    assert_eq!(
        trace.into_inner().join(" "),
        "w:2638:10 r:2638 timeout:3e1 recover r:2638"
    );
}

#[test]
#[ignore = "requires original runlist preemption instructions"]
fn compare_original_runlist_preempt() {
    let path = std::env::var_os("NV_RS_GV100_PREEMPT_ORACLE").unwrap();
    let oracle = std::fs::read_to_string(path).unwrap();
    let mut count = 0;
    for row in oracle.lines() {
        let (inputs, expected) = row.split_once(';').unwrap();
        let inputs: Vec<_> = inputs
            .split_whitespace()
            .map(|n| u32::from_str_radix(n, 16).unwrap())
            .collect();
        let [runlist, blocked, lost, disabled, enabled, override_, restricted, scenario, status] =
            inputs.as_slice()
        else {
            panic!("invalid preemption case");
        };
        let policy = Policy {
            blocked_917: *blocked as u8,
            lost_or_disabled_918: *lost as u16,
            blocked_926: *disabled as u8,
            restriction_enabled_52f3: *enabled != 0,
            restriction_disabled_52f2: *override_ != 0,
        };
        let mask = 1 << *runlist;
        let (pending, statuses): (VecDeque<u32>, VecDeque<u32>) = match scenario {
            0 => ([0].into(), [].into()),
            1 => ([mask, mask, 0].into(), [0xf, 0].into()),
            2 => ([mask, mask].into(), [0, 0x65].into()),
            3 => ([].into(), [].into()),
            _ => panic!("invalid scenario"),
        };
        let trace = RefCell::new(Vec::new());
        let mut io = Registers {
            trace: &trace,
            pending,
            failed_write: false,
        };
        let mut owner = Owner {
            trace: &trace,
            statuses,
            restricted: *restricted != 0,
        };
        let mut command = Request::new(*runlist as u8).ok().unwrap();
        let mut result = command
            .issue(&mut io, &policy, &mut owner)
            .unwrap()
            .status();
        if result == NvStatus::OK && *scenario != 3 {
            let Wait::Complete(done) = command
                .wait(&mut io, &mut owner, NonZeroU32::new(4).unwrap())
                .unwrap()
            else {
                panic!("exhausted test budget");
            };
            result = done.status();
        }
        assert_eq!(result.0, *status, "{row}");
        assert_eq!(trace.into_inner().join(" "), expected, "{row}");
        count += 1;
    }
    assert_eq!(count, 144);
}

/// The engine status words stock 580.178.04 read on an idle V100 at load (CTX_STATUS 0, the ids of
/// the last contexts left in place) hold nobody, and a word for each unit that does is found.
#[test]
fn gv100_group_is_on_the_gpu_while_a_status_word_names_it() {
    let status = |unit: Option<(u32, u32)>| {
        move |reg: u32| match unit {
            Some((busy, raw)) if busy == reg => Some(raw),
            _ if reg >= 0x3080 => Some(0),
            _ => {
                Some([0x1002_1002, 0x1182_154a, 0x1404_1280, 0x1050_10a0][(reg as usize >> 3) & 3])
            }
        }
    };
    for group in [0, 2, 0x54a, 0x280, 0xa0] {
        assert_eq!(gv100_group_on_gpu(group, status(None)), Some(false));
    }
    let units = (0..14)
        .map(|p| 0x3080 + 4 * p)
        .chain((0..15).map(|e| 0x2640 + 8 * e));
    for reg in units {
        // Group 5 valid, saving, and loading in place of group 9.
        for raw in [0x3005, 0xd005, 0x1005_b009] {
            assert_eq!(gv100_group_on_gpu(5, status(Some((reg, raw)))), Some(true));
            assert_eq!(gv100_group_on_gpu(6, status(Some((reg, raw)))), Some(false));
        }
        assert_eq!(
            gv100_group_on_gpu(5, |r| if r == reg { None } else { Some(0) }),
            None
        );
    }
    assert_eq!(gv100_group_on_gpu(4096, |_| Some(0)), None);
}
