//! Proprietary580 PF time programming and StateInitLocked. Static timer
//! vtable+168 is _nv059663rm. HAL+190 selects _nv059661rm on GV100 and
//! _nv059660rm on GM107. StateLoad and event restoration are separate stages.
use super::{super::chip_arch::ArchFamily, super::registers::RegisterIo, ExecutedStatus};
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_abi::NvStatus;

pub const CONTROL: u32 = 0x9430;
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemTime {
    pub seconds: u32,
    pub microseconds: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    ControlMessage4e,
    ControlMessage50,
    Assertion50,
}
pub trait Io: RegisterIo {
    /// Actual os_get_system_time: wall-clock seconds/useconds, each u32.
    fn system_time(&mut self) -> Result<SystemTime, NvStatus>;
    fn diagnostic(&mut self, diagnostic: Diagnostic) -> Result<(), NvStatus>;
}
/// Live fields of the same locked GPU/timer owner, not PCI-derived defaults.
pub struct Selection {
    pub gpu_90b: bool,
    pub timer_24e: bool,
    pub gpu_998: bool,
    pub gpu_69e4: u32,
    pub gpu_e01: bool,
}
pub struct InitState {
    busy_2518: AtomicU32,
    started_251c: bool,
    unavailable: Option<NvStatus>,
}
impl InitState {
    /// Seed the busy marker from the owner. ConstructEngine clears +251c.
    pub const fn from_owner(busy_2518: u32) -> Self {
        Self {
            busy_2518: AtomicU32::new(busy_2518),
            started_251c: false,
            unavailable: None,
        }
    }
    pub fn busy(&self) -> u32 {
        self.busy_2518.load(Ordering::SeqCst)
    }
    pub fn unavailable(&self) -> Option<NvStatus> {
        self.unavailable
    }
    pub fn started_251c(&self) -> bool {
        self.started_251c
    }
}
/// 059661: check control, take wall-clock sample, then write HI before LO.
/// Inner NVstatus is an executed helper result; outer errors mean unavailable
/// primitives/diagnostics and must never be normalized to executed success.
pub fn program_time<I: Io>(io: &mut I) -> Result<ExecutedStatus, NvStatus> {
    if io.read32(CONTROL)? & 0x10 == 0 {
        io.diagnostic(Diagnostic::ControlMessage4e)?;
        io.diagnostic(Diagnostic::ControlMessage50)?;
        io.diagnostic(Diagnostic::Assertion50)?;
        return Ok(ExecutedStatus::completed(NvStatus(0x6b)));
    }
    write_time(io)?;
    Ok(ExecutedStatus::completed(NvStatus::OK))
}

fn write_time<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    let time = io.system_time()?;
    // Both original inputs are widened before multiplication. A scripted
    // noncanonical useconds input is not silently normalized or truncated.
    let ns = (u64::from(time.seconds) * 1_000_000 + u64::from(time.microseconds)) * 1000;
    io.write32(super::TIME_HI, (ns >> 32) as u32)?;
    io.write32(super::TIME_LO, ns as u32)
}

enum TimeProgramming {
    Gv100,
    Gm107,
}

/// 059663: the atomic field is a busy marker, not a mutual-exclusion lock.
/// Original CAS loops set it even when already1. The owning lock is required
/// independently. Executed helper failures are ignored exactly as original.
pub fn initialize_locked<I: Io>(
    io: &mut I,
    state: &mut InitState,
    selection: &Selection,
) -> Result<ExecutedStatus, NvStatus> {
    initialize_locked_with(io, state, selection, TimeProgramming::Gv100)
}

/// The GM107 wrapper reaches _nv059660rm, which programs TIME_HI and TIME_LO
/// and then sets the owned timer's +251c byte. The same owner lock is required.
pub fn gm107_initialize_locked<I: Io>(
    io: &mut I,
    state: &mut InitState,
    selection: &Selection,
) -> Result<ExecutedStatus, NvStatus> {
    initialize_locked_with(io, state, selection, TimeProgramming::Gm107)
}

/// _nv059663rm, routed by the `PMC_BOOT_0` chip family.
///
/// Golden `mmiotrace` of the stock 580.178.04 driver on GP107M reads
/// `NV_PTIMER_TIME_CTRL` (`0x9430`) zero times and seeds `TIME_HI` then `TIME_LO`
/// directly just before devinit - the pre-Volta (GM107) timer HAL. On GP107M the
/// `0x9430` read instead returns the `0xbad00200` PRI decode fault, so the GV100
/// `program_time` bails with `NV_ERR_TIMEOUT` (`0x6b`) and leaves PTIMER unseeded
/// (Blocker #3). Only the Pascal family is rerouted onto the direct `write_time`
/// path. Volta - `initialize_locked`'s HAL - and every other or unknown family
/// are unchanged, so this cannot regress GV100+. Kepler and Maxwell keep the
/// existing behavior until each contour has its own golden capture proving the
/// same routing; the entry is intentionally conservative.
pub fn initialize_locked_for_chip<I: Io>(
    io: &mut I,
    state: &mut InitState,
    selection: &Selection,
    boot0: u32,
) -> Result<ExecutedStatus, NvStatus> {
    let programming = if uses_direct_time_seed(boot0) {
        TimeProgramming::Gm107
    } else {
        TimeProgramming::Gv100
    };
    initialize_locked_with(io, state, selection, programming)
}

/// Single source of truth for "this `PMC_BOOT_0` seeds PTIMER directly" (the pre-Volta GM107
/// `write_time` path, no `NV_PTIMER_TIME_CTRL` read). Both the HAL dispatch above and the legacy
/// cold-post gate in `run_gp104_devinit` call this so the two cannot drift (`AGENTS.md` §4). Only
/// the Pascal family qualifies; every other or undecodable family, including a failed/poison
/// `PMC_BOOT_0` read, returns `false` and leaves the timer sequence untouched. See
/// [`initialize_locked_for_chip`] for the GP107M golden rationale.
pub fn uses_direct_time_seed(boot0: u32) -> bool {
    matches!(
        ArchFamily::from_boot0_arch((boot0 >> 20) & 0x1ff),
        Some(ArchFamily::Pascal)
    )
}

fn initialize_locked_with<I: Io>(
    io: &mut I,
    state: &mut InitState,
    selection: &Selection,
    programming: TimeProgramming,
) -> Result<ExecutedStatus, NvStatus> {
    if let Some(error) = state.unavailable {
        return Err(error);
    }
    if !selection.gpu_90b && selection.timer_24e {
        return Ok(ExecutedStatus::completed(NvStatus::OK));
    }
    state.busy_2518.swap(1, Ordering::SeqCst);
    if !(selection.gpu_998 && selection.gpu_69e4 == 4) && !selection.gpu_e01 {
        let outcome = match programming {
            TimeProgramming::Gv100 => program_time(io).map(|_| ()),
            TimeProgramming::Gm107 => write_time(io).map(|()| state.started_251c = true),
        };
        if let Err(error) = outcome {
            // Replacement-only unavailable state: preserve partial side effects
            // and quarantine retries instead of falsely completing recovery.
            state.unavailable = Some(error);
            return Err(error);
        }
    }
    state.busy_2518.swap(0, Ordering::SeqCst);
    Ok(ExecutedStatus::completed(NvStatus::OK))
}
#[cfg(test)]
#[path = "init_tests.rs"]
mod tests;
