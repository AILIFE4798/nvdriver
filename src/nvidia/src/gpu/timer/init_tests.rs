extern crate std;
use super::*;
use std::vec::Vec;
struct Case {
    operation: u8,
    bits: u8,
    mode: u32,
    initial_busy: u32,
    seconds: u32,
    microseconds: u32,
    control: u32,
    status: u32,
    busy: u32,
    events: &'static [(u8, u32, u32)],
}
include!("init_vectors.rs");
struct Backend {
    time: SystemTime,
    control: u32,
    events: Vec<(u8, u32, u32)>,
    fail: Option<usize>,
}
impl Backend {
    fn event(&mut self, event: (u8, u32, u32)) -> Result<(), NvStatus> {
        self.events.push(event);
        if self.fail == Some(self.events.len() - 1) {
            Err(NvStatus::NOT_SUPPORTED)
        } else {
            Ok(())
        }
    }
}
impl RegisterIo for Backend {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.event((0, offset, self.control))?;
        Ok(self.control)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.event((2, offset, value))
    }
}
impl Io for Backend {
    fn system_time(&mut self) -> Result<SystemTime, NvStatus> {
        self.event((1, self.time.seconds, self.time.microseconds))?;
        Ok(self.time)
    }
    fn diagnostic(&mut self, event: Diagnostic) -> Result<(), NvStatus> {
        let tag = match event {
            Diagnostic::ControlMessage4e => 0x4e0000,
            Diagnostic::ControlMessage50 => 0x500000,
            Diagnostic::Assertion50 => 0x50,
        };
        self.event((3, tag, 0))
    }
}
fn selection(bits: u8, mode: u32) -> Selection {
    Selection {
        gpu_90b: bits & 1 != 0,
        timer_24e: bits & 2 != 0,
        gpu_998: bits & 4 != 0,
        gpu_69e4: mode,
        gpu_e01: bits & 8 != 0,
    }
}
#[test]
fn original_full_wrapper_and_programming_instructions_match_status_fields_and_order() {
    assert_eq!(CASES.len(), 2175);
    for c in CASES {
        let mut backend = Backend {
            time: SystemTime {
                seconds: c.seconds,
                microseconds: c.microseconds,
            },
            control: c.control,
            events: Vec::new(),
            fail: None,
        };
        let mut state = InitState::from_owner(c.initial_busy);
        let status = if c.operation == 0 {
            program_time(&mut backend)
        } else {
            initialize_locked(&mut backend, &mut state, &selection(c.bits, c.mode))
        };
        assert_eq!(status.map(|s| s.status()), Ok(NvStatus(c.status)));
        assert_eq!(state.busy(), c.busy);
        assert!(!state.started_251c());
        assert_eq!(state.unavailable(), None);
        assert_eq!(backend.events, c.events);
    }
}

#[test]
#[ignore = "requires tools/check_gpu_timer_init_binary.py --gm107"]
fn gm107_wrapper_matches_original_hal_programming() {
    let path = std::env::var_os("NV_RS_GM107_TIMER_INIT_ORACLE")
        .expect("generate the GM107 timer init oracle first");
    let fixture = std::fs::read_to_string(path).unwrap();
    let mut count = 0;
    for line in fixture.lines() {
        let (fields, events) = line.split_once(';').unwrap();
        let fields: Vec<u32> = fields
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect();
        let [bits, mode, busy, started, seconds, microseconds, status, final_busy, final_started] =
            <[u32; 9]>::try_from(fields).unwrap();
        let mut backend = Backend {
            time: SystemTime {
                seconds,
                microseconds,
            },
            control: 0,
            events: Vec::new(),
            fail: None,
        };
        let mut state = InitState::from_owner(busy);
        state.started_251c = started != 0;
        let actual =
            gm107_initialize_locked(&mut backend, &mut state, &selection(bits as u8, mode));
        assert_eq!(actual.map(|s| s.status()), Ok(NvStatus(status)), "{line}");
        assert_eq!(state.busy(), final_busy, "{line}");
        assert_eq!(state.started_251c(), final_started != 0, "{line}");
        assert_eq!(state.unavailable(), None, "{line}");
        let actual_events: Vec<_> = backend
            .events
            .iter()
            .map(|(op, first, second)| std::format!("{op}:{first}:{second}"))
            .collect();
        assert_eq!(actual_events.join(" "), events, "{line}");
        count += 1;
    }
    assert_eq!(count, 1440);
}

#[test]
fn unavailable_services_keep_partial_busy_state_and_quarantine_all_retries() {
    for (control, count) in [(16, 4), (0, 4)] {
        for failure in 0..count {
            let mut backend = Backend {
                time: SystemTime {
                    seconds: 1,
                    microseconds: 2,
                },
                control,
                events: Vec::new(),
                fail: Some(failure),
            };
            let mut state = InitState::from_owner(7);
            assert_eq!(
                initialize_locked(&mut backend, &mut state, &selection(1, 0)).map(|s| s.status()),
                Err(NvStatus::NOT_SUPPORTED)
            );
            assert_eq!(state.busy(), 1);
            assert_eq!(state.unavailable(), Some(NvStatus::NOT_SUPPORTED));
            assert_eq!(backend.events.len(), failure + 1);
            backend.events.clear();
            backend.fail = None;
            // Even changing to the original early-return branch cannot turn
            // an unavailable partial operation into successful recovery.
            assert_eq!(
                initialize_locked(&mut backend, &mut state, &selection(2, 0)).map(|s| s.status()),
                Err(NvStatus::NOT_SUPPORTED)
            );
            assert!(backend.events.is_empty());
        }
    }
}

#[test]
fn gm107_sets_started_only_after_both_writes_and_quarantines_failures() {
    for failure in [None, Some(0), Some(1), Some(2)] {
        let mut backend = Backend {
            time: SystemTime {
                seconds: 5,
                microseconds: 2,
            },
            control: 0,
            events: Vec::new(),
            fail: failure,
        };
        let mut state = InitState::from_owner(7);
        let result = gm107_initialize_locked(&mut backend, &mut state, &selection(1, 0));
        let expected = [
            (1, 5, 2),
            (2, super::super::TIME_HI, 1),
            (2, super::super::TIME_LO, 705_034_704),
        ];
        if let Some(index) = failure {
            assert_eq!(result.map(|s| s.status()), Err(NvStatus::NOT_SUPPORTED));
            assert_eq!(backend.events, expected[..=index]);
            assert!(!state.started_251c());
            assert_eq!(state.busy(), 1);
            backend.events.clear();
            backend.fail = None;
            assert_eq!(
                gm107_initialize_locked(&mut backend, &mut state, &selection(2, 0))
                    .map(|s| s.status()),
                Err(NvStatus::NOT_SUPPORTED)
            );
            assert!(backend.events.is_empty());
        } else {
            assert_eq!(result.map(|s| s.status()), Ok(NvStatus::OK));
            assert_eq!(backend.events, expected);
            assert!(state.started_251c());
            assert_eq!(state.busy(), 0);
        }
    }
}

// GP107M (Pascal) golden contour: the stock 580.178.04 driver never reads
// NV_PTIMER_TIME_CTRL (0x9430); it seeds TIME_HI then TIME_LO directly. On this
// hardware the 0x9430 read returns the 0xbad00200 PRI decode fault, so routing
// Pascal to the GM107 write_time path is what actually starts PTIMER.
#[test]
fn pascal_boot0_seeds_time_directly_and_never_reads_control() {
    let mut backend = Backend {
        time: SystemTime {
            seconds: 5,
            microseconds: 2,
        },
        control: 0xbad0_0200,
        events: Vec::new(),
        fail: None,
    };
    let mut state = InitState::from_owner(7);
    // PMC_BOOT_0 architecture field (boot0 >> 20) & 0x1ff = 0x137 -> Pascal.
    let result =
        initialize_locked_for_chip(&mut backend, &mut state, &selection(1, 0), 0x1370_0000);
    assert_eq!(result.map(|s| s.status()), Ok(NvStatus::OK));
    assert_eq!(
        backend.events,
        [
            (1, 5, 2),
            (2, super::super::TIME_HI, 1),
            (2, super::super::TIME_LO, 705_034_704),
        ]
    );
    // No control read, even with the poison value in place.
    assert!(!backend
        .events
        .iter()
        .any(|(op, offset, _)| *op == 0 && *offset == CONTROL));
    assert!(state.started_251c());
    assert_eq!(state.busy(), 0);
    assert_eq!(state.unavailable(), None);
}

// GV100 (Volta) keeps its HAL: _nv059661rm reads the control register first and
// only then seeds, and the direct-path +251c byte stays clear.
#[test]
fn volta_boot0_still_reads_control_before_seeding() {
    let mut backend = Backend {
        time: SystemTime {
            seconds: 5,
            microseconds: 2,
        },
        control: 0x10,
        events: Vec::new(),
        fail: None,
    };
    let mut state = InitState::from_owner(7);
    // (boot0 >> 20) & 0x1ff = 0x140 -> Volta (GV100).
    let result =
        initialize_locked_for_chip(&mut backend, &mut state, &selection(1, 0), 0x1400_0000);
    assert_eq!(result.map(|s| s.status()), Ok(NvStatus::OK));
    assert_eq!(
        backend.events,
        [
            (0, CONTROL, 0x10),
            (1, 5, 2),
            (2, super::super::TIME_HI, 1),
            (2, super::super::TIME_LO, 705_034_704),
        ]
    );
    assert!(!state.started_251c());
    assert_eq!(state.busy(), 0);
}

// The shared gate predicate is the single source of truth for both the legacy cold-post seed
// (`run_gp104_devinit`) and the HAL dispatch above (`AGENTS.md` §4). Only Pascal seeds directly;
// a non-Pascal or an undecodable / poison `PMC_BOOT_0` read must be rejected so the cold-post
// path leaves the timer untouched (no seed, no `544d0001` note).
#[test]
fn uses_direct_time_seed_is_pascal_only_and_rejects_unknown_boot0() {
    // Pascal range endpoints and the GP107M value (0x137) all seed directly.
    assert!(uses_direct_time_seed(0x1300_0000));
    assert!(uses_direct_time_seed(0x1370_0000));
    assert!(uses_direct_time_seed(0x13f0_0000));
    // Volta (0x140), an all-zero read, and the 0xbad00200 PRI fault are not Pascal.
    assert!(!uses_direct_time_seed(0x1400_0000));
    assert!(!uses_direct_time_seed(0x0000_0000));
    assert!(!uses_direct_time_seed(0xbad0_0200));
}
