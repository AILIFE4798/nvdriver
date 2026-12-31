//! GV100 PF non-deferred runlist preemption (_nv028101rm).
//! Retain the live runlist owner, timeout and register route across waits.
use super::load::{ENGINE_STATUS, PBDMA_STATUS};
use crate::gpu::{bringup::ExecutedStatus, registers::RegisterIo};
use crate::mmu::gv100_channel::{engine_references_channel_or_tsg, pbdma_references_tsg, Id};
use core::num::NonZeroU32;
use nv_rs_abi::NvStatus;

pub const PREEMPT: u32 = 0x2638;

/// Live fields used by _nv040361rm before looking up the runlist restriction.
pub struct Policy {
    pub blocked_917: u8,
    pub lost_or_disabled_918: u16,
    pub blocked_926: u8,
    pub restriction_enabled_52f3: bool,
    pub restriction_disabled_52f2: bool,
}

impl Policy {
    pub(super) fn restriction_applies(&self) -> bool {
        self.blocked_917 == 0
            && self.lost_or_disabled_918 == 0
            && self.blocked_926 == 0
            && self.restriction_enabled_52f3
            && !self.restriction_disabled_52f2
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Diagnostic {
    Restricted(u8),
    TimedOut(u8),
}

pub trait Services {
    /// Read the initialized restriction tree for this live FIFO.
    fn restricted(&mut self, runlist: u8) -> Result<bool, NvStatus>;
    /// Original _nv059505rm using the caller's actual timeout record.
    fn check_timeout(&mut self, source_line: u32) -> Result<ExecutedStatus, NvStatus>;
    /// Original _nv037737rm service with flags zero. Reuse this register
    /// owner and the retained recovery machinery to avoid recursive locking.
    fn service_recovery(&mut self, io: &mut dyn RegisterIo) -> Result<(), NvStatus>;
    fn diagnostic(&mut self, event: Diagnostic);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    New,
    Rejected,
    WriteUncertain,
    Issued,
    Cleared,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wait {
    Pending,
    Complete(ExecutedStatus),
}

/// One request. The enclosing owner retains all GPU resources after a
/// possibly visible write, including a transport failure or timeout.
pub struct Request {
    runlist: u8,
    phase: Phase,
}

impl Request {
    pub fn new(runlist: u8) -> Result<Self, NvStatus> {
        if runlist >= 32 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Self {
            runlist,
            phase: Phase::New,
        })
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The selected pre-issue hooks _nv027676rm / _nv027678rm return zero.
    /// A successful request can be left issued for the issue-only caller.
    pub fn issue(
        &mut self,
        io: &mut impl RegisterIo,
        policy: &Policy,
        services: &mut (impl Services + ?Sized),
    ) -> Result<ExecutedStatus, NvStatus> {
        if self.phase != Phase::New {
            return Err(NvStatus(0x40));
        }
        if policy.restriction_applies() && services.restricted(self.runlist)? {
            self.phase = Phase::Rejected;
            services.diagnostic(Diagnostic::Restricted(self.runlist));
            return Ok(ExecutedStatus::completed(NvStatus(0x40)));
        }

        self.phase = Phase::WriteUncertain;
        io.write32(PREEMPT, 1 << self.runlist)?;
        self.phase = Phase::Issued;
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    /// _nv028344rm reads status before checking the shared timeout. Only
    /// the executed timeout code 0x65 stops it with original status 3.
    /// Returning Pending for a bounded poll preserves the issued request
    /// and timeout record. Bit clear alone does not drain all GPU users.
    pub fn wait(
        &mut self,
        io: &mut impl RegisterIo,
        services: &mut (impl Services + ?Sized),
        max_reads: NonZeroU32,
    ) -> Result<Wait, NvStatus> {
        if self.phase != Phase::Issued {
            return Err(NvStatus(0x40));
        }
        let mask = 1 << self.runlist;
        for _ in 0..max_reads.get() {
            if io.read32(PREEMPT)? & mask == 0 {
                self.phase = Phase::Cleared;
                return Ok(Wait::Complete(ExecutedStatus::completed(NvStatus::OK)));
            }
            if services.check_timeout(0x3e1)?.status() == NvStatus(0x65) {
                // The selected failure cleanup _nv027672rm returns directly.
                self.phase = Phase::TimedOut;
                services.diagnostic(Diagnostic::TimedOut(self.runlist));
                return Ok(Wait::Complete(ExecutedStatus::completed(NvStatus(3))));
            }
            // The selected _nv049819rm scheduling hook returns directly.
            services.service_recovery(io)?;
        }
        Ok(Wait::Pending)
    }
}

/// PBDMA and engine status words of a GV100 (nvgpu `hw_fifo_gv100.h`). A stock 580 load on a V100
/// reads 14 from the PBDMA count register and all 15 engine words.
const GV100_PBDMAS: u32 = 14;
const GV100_ENGINES: u32 = 15;

/// Whether a GV100 still has `group` loaded, loading or saving: one pass over the status words
/// `_nv028339rm` waits on, PBDMAs first. It reads those of the group's runlist; a group id is unique
/// on the GPU, so reading all of them asks the same and needs no runlist. The preempt pending bit
/// (0x2634 bit 20) is no answer: it is one bit for all groups, and stock does not read it here.
///
/// `read` gives `None` for a word that could not be read, and so does this function: unknown is not
/// off the GPU. An active word that names a bare channel can't be told from this group's (stock
/// asserts on a PBDMA, and compares an engine with the group's first channel), so it counts too.
pub fn gv100_group_on_gpu(group: u32, mut read: impl FnMut(u32) -> Option<u32>) -> Option<bool> {
    let group = Id::new(group).ok()?;
    let bare_channel = |raw: u32| raw & 0xe000 != 0 && raw & 0x1000 == 0;
    for i in 0..GV100_PBDMAS {
        let raw = read(PBDMA_STATUS + 4 * i)?;
        if bare_channel(raw) || pbdma_references_tsg(raw, group) {
            return Some(true);
        }
    }
    for i in 0..GV100_ENGINES {
        let raw = read(ENGINE_STATUS + 8 * i)?;
        if bare_channel(raw) || engine_references_channel_or_tsg(raw, group, group) {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
#[path = "preempt_tests.rs"]
mod tests;
