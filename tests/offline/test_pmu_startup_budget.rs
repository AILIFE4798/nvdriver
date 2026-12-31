// Host providers for test_pmu_startup_budget.py. Production Start::run, NVDEC,
// the deadline helpers and the queue write callback are included by the runner.
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    level_guard, nvdec_hs_run as flcn, pmu_fbq, registers::RegisterIo, wpr_blob,
};
use std::{cell::Cell, ptr::NonNull};

const DEFAULT_US: u32 = 4_000_000;
const WINDOW: u64 = 32_000_000_000;
const MS: u64 = 1_000_000;
thread_local! { static NOW: Cell<u64> = const { Cell::new(0) }; }
mod clock {
    pub struct LinuxClock;
    impl LinuxClock {
        pub fn monotonic_ns(self) -> u64 {
            super::NOW.get()
        }
    }
}
unsafe fn nv_rs_os_busy_us(us: u32) {
    NOW.set(NOW.get() + u64::from(us) * 1000);
}
unsafe fn nv_rs_runtime_engines() -> bool {
    true
}

#[derive(Default)]
struct Registers {
    after_fecs: u64,
    dma: u32,
    other_checks: u32,
    absent: bool,
    video_checks: u32,
    read_ns: u64,
    stage_ns: u64,
    fail: bool,
    reject_fecs: bool,
    accesses: Vec<u32>,
    calls: Vec<u64>,
    writes: Vec<(u32, u32)>,
    runtime: bool,
    unloaded: bool,
}
impl Registers {
    fn pci_token(&self) {}
}
impl RegisterIo for Registers {
    fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
        use nv_rs_core::gpu::video_falcon::{VideoEngine, FALCON_SCTL, FALCON_SCTL_LSMODE};
        if reg == VideoEngine::Sec2.base() + FALCON_SCTL
            || reg == VideoEngine::Nvenc0.base() + FALCON_SCTL
        {
            self.other_checks += 1;
            return Ok(0);
        }
        if reg == flcn::NVDEC_BASE + FALCON_SCTL {
            self.video_checks += 1;
            return Ok(FALCON_SCTL_LSMODE);
        }
        self.accesses.push(reg);
        Ok(match reg {
            0x200 => 1 << 15,
            r if r == flcn::NVDEC_BASE + flcn::DMACTL => {
                NOW.set(NOW.get() + self.read_ns);
                self.dma
            }
            _ => 0,
        })
    }
    fn write32(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((reg, value));
        Ok(())
    }
}

mod ls {
    use super::NvStatus;
    pub use nv_rs_core::gpu::falcon_ls_start::{ENGINE_RESET, IRQDEST, IRQMSET};
    pub trait Io {
        fn lsfm_request(
            &mut self,
            falcon: u32,
            flags: u32,
            word: u32,
        ) -> Result<NvStatus, NvStatus>;
    }
}
impl ls::Io for PmuIo<'_, '_> {
    fn lsfm_request(&mut self, falcon: u32, flags: u32, word: u32) -> Result<NvStatus, NvStatus> {
        assert_eq!((falcon, flags, word), (wpr_blob::FALCON_NVDEC, 0, 0));
        self.registers
            .calls
            .push(self.deadline(0).saturating_sub(NOW.get()));
        NOW.set(NOW.get() + self.registers.stage_ns);
        if self.registers.stage_ns != 0 {
            // Message draining must still be able to advance the tail.
            self.write32(pmu_fbq::MSGQ_TAIL, 1).unwrap();
        }
        self.write32(pmu_fbq::LPQ_HEAD, 1)?;
        if self.registers.fail {
            return Err(pmu_fbq::TIMEOUT);
        }
        Ok(NvStatus::OK)
    }
}
type LockedGpuRegisters = Registers;
struct EngineRecord(u32);
impl EngineRecord {
    fn descriptor(&self) -> u32 {
        self.0
    }
}
struct Notes(());
const NOTE_BUDGET: u32 = 1;
const NOTE_READBACK: u32 = 2;
const READBACK: () = ();
impl Notes {
    fn note(&self, code: u32, _: u32) {
        assert_ne!(code, NOTE_BUDGET);
        assert_ne!(
            code, 0x504d_0088,
            "video setup emitted a synthetic VFE-loaded note"
        );
    }
    fn registers(&self, _: &Registers, _: &(), _: u32) {}
}
struct Sec2;
impl Sec2 {
    fn started(&self) -> bool {
        false
    }
}
struct Persist {
    sec2: Sec2,
    budget: Option<level_guard::Budget>,
    nvdec_pending: bool,
}
struct Fixed {
    default_us: u32,
}
struct Parts<'a> {
    persist: NonNull<Persist>,
    fixed: &'a Fixed,
    notes: Notes,
    records: &'a [EngineRecord],
}
struct PmuIo<'a, 'b> {
    registers: &'a mut Registers,
    parts: &'a mut Parts<'b>,
}
impl PmuIo<'_, '_> {
    fn reg_write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
struct Start<'a> {
    parts: &'a mut Parts<'a>,
    steps: u32,
    ran: bool,
    descriptor: (),
    nvdec_wpr_addr: Option<u64>,
    firmware: (),
    runtime_result: (),
}
fn pmu_load(_: &mut PmuIo) -> bool {
    true
}
fn wait_init(_: &mut PmuIo) -> bool {
    true
}
fn sec2_start(_: &mut PmuIo, _: ()) -> bool {
    true
}
fn fecs_discover(io: &mut PmuIo, _: ()) -> bool {
    assert_eq!(
        field!(io, budget).unwrap().deadline_ns(),
        NOW.get() + WINDOW
    );
    if !io.registers.runtime {
        NOW.set(io.registers.after_fecs);
    }
    !io.registers.reject_fecs
}
fn drain(_: &mut PmuIo) {}
fn steady_state(io: &mut PmuIo) {
    io.registers.runtime = true;
    assert!(!*field!(io, nvdec_pending));
    NOW.set(WINDOW * 2);
    assert_eq!(io.deadline(0), NOW.get() + 4_000 * MS);
    assert_eq!(io.deadline(50), NOW.get() + 50_000);
    assert!(reset_budget(io, ()));
    assert!(field!(io, budget).is_none());
}
fn sec2_unload(io: &mut PmuIo) -> bool {
    assert!(field!(io, budget).is_none());
    assert_eq!(io.deadline(0), NOW.get() + 4_000 * MS);
    io.registers.unloaded = true;
    true
}

fn run(mut regs: Registers, wpr: Option<u64>) -> Registers {
    NOW.set(0);
    let mut state = Persist {
        sec2: Sec2,
        budget: None,
        nvdec_pending: false,
    };
    let mut parts = Parts {
        persist: NonNull::from(&mut state),
        fixed: &Fixed {
            default_us: DEFAULT_US,
        },
        notes: Notes(()),
        records: if !regs.absent {
            &[
                EngineRecord(flcn::NVDEC_ENGINE),
                EngineRecord(nv_rs_core::rmapi::channel::ENGDESC_NVENC),
            ]
        } else {
            &[EngineRecord(nv_rs_core::rmapi::channel::ENGDESC_NVENC)]
        },
    };
    let mut start = Start {
        parts: &mut parts,
        steps: STEP_FILLS,
        ran: false,
        descriptor: (),
        nvdec_wpr_addr: wpr,
        firmware: (),
        runtime_result: (),
    };
    start.run(&mut regs, (), ());
    assert!(start.ran && regs.unloaded);
    if regs.reject_fecs {
        assert!(!regs.runtime && regs.other_checks == 0);
        assert_eq!(
            start.steps,
            STEP_FILLS | STEP_PMU_LOAD | STEP_INIT | STEP_SEC2 | STEP_SEC2_UNLOAD
        );
        return regs;
    }
    assert!(regs.runtime);
    assert_eq!(regs.other_checks, 2);
    assert_eq!(
        start.steps | STEP_GRAPHICS | STEP_PMU_UNLOAD | STEP_CLEANUP,
        STEPS_ALL
    );
    regs
}

#[test]
fn failed_fecs_skips_runtime_and_preserves_unload() {
    let r = run(
        Registers {
            reject_fecs: true,
            after_fecs: WINDOW,
            ..Default::default()
        },
        Some(1),
    );
    assert!(r.accesses.is_empty() && r.writes.is_empty());
}

#[test]
fn spent_exact_or_late_and_absent_skip_without_io() {
    for (after_fecs, wpr) in [(WINDOW, Some(1)), (WINDOW + 1, Some(1)), (0, None)] {
        let r = run(
            Registers {
                after_fecs,
                absent: wpr.is_none(),
                ..Default::default()
            },
            wpr,
        );
        assert_eq!(r.video_checks, 0);
        assert!(r.accesses.is_empty() && r.writes.is_empty() && r.calls.is_empty());
    }
}

#[test]
fn expiry_during_busy_or_ready_read_and_bus_loss() {
    for dma in [6, 0, u32::MAX] {
        let r = run(
            Registers {
                after_fecs: WINDOW - MS,
                read_ns: MS,
                dma,
                ..Default::default()
            },
            Some(1),
        );
        assert_eq!(
            r.accesses,
            [
                0x200,
                flcn::NVDEC_BASE + ls::ENGINE_RESET,
                flcn::NVDEC_BASE + flcn::DMACTL
            ]
        );
        assert_eq!(
            r.writes,
            [
                (flcn::NVDEC_BASE + ls::ENGINE_RESET, 1),
                (flcn::NVDEC_BASE + ls::ENGINE_RESET, 0)
            ]
        );
        assert!(r.calls.is_empty());
    }
}

#[test]
fn expiry_during_staging_blocks_the_doorbell() {
    let r = run(
        Registers {
            after_fecs: WINDOW - MS,
            stage_ns: MS,
            ..Default::default()
        },
        Some(1),
    );
    assert_eq!(r.calls, [MS]);
    assert_eq!(&r.writes[2..], &[(pmu_fbq::MSGQ_TAIL, 1)]);
}

#[test]
fn remaining_time_and_published_paths() {
    for (after_fecs, remaining, fail) in [
        (0, 4000 * MS, false),
        (WINDOW - MS, MS, true),
        (WINDOW - 1, 1, false),
    ] {
        let r = run(
            Registers {
                after_fecs,
                fail,
                ..Default::default()
            },
            Some(1),
        );
        assert_eq!(r.video_checks, 1);
        assert_eq!(r.calls, [remaining]);
        assert_eq!(r.writes[2], (pmu_fbq::LPQ_HEAD, 1));
        if fail {
            assert_eq!(
                r.writes[3].0,
                flcn::NVDEC_BASE + nv_rs_core::gpu::video_falcon::FALCON_IRQMCLR
            );
        } else {
            assert_eq!(
                r.writes
                    .iter()
                    .filter(|&&(reg, val)| reg == flcn::NVDEC_BASE + flcn::CPUCTL
                        && val == flcn::CPUCTL_STARTCPU)
                    .count(),
                2
            );
        }
    }
}

#[test]
fn teardown_still_resets_registered_nvdec_after_expiry() {
    let mut regs = run(
        Registers {
            after_fecs: WINDOW,
            ..Default::default()
        },
        Some(1),
    );
    regs.writes.clear();
    runtime_video_unload(&mut regs, &[EngineRecord(flcn::NVDEC_ENGINE)]);
    let reset = flcn::NVDEC_BASE + ls::ENGINE_RESET;
    assert!(regs.writes.ends_with(&[(reset, 1), (reset, 0)]));
}

#[test]
fn registered_without_wpr_keeps_the_video_pass() {
    for after_fecs in [0, WINDOW, WINDOW + 1] {
        let r = run(
            Registers {
                after_fecs,
                ..Default::default()
            },
            None,
        );
        assert!(r.calls.is_empty());
        assert_eq!(r.video_checks, 1);
    }
}
