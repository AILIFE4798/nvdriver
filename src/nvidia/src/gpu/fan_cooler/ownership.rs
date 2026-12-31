//! Pure value-based GV100 PMU `RM_PMU_UNIT_FAN` (`0x12`) load ownership transitions.
//!
//! Deliberately stricter than stock 580.178.04 (stock divergence SD-30): static analysis of
//! `_nv013281rm` / `_nv027073rm` / `_nv027074rm` / `_nv013279rm` / `_nv013280rm` shows stock
//! sends a per-GPU `bLoad` boolean without an ACK/uncertainty record, outer `_nv013279rm` clears
//! the unload return status after teardown while `_nv027074rm` inspects the direct `FAN_LOAD`
//! status (so outer success never proves PMU release), and no stock topology-retarget ACK reuse
//! is established.
//!
//! [`PmuFanOwnership`] is a pure `Copy` value type: it holds no mutable session or transport
//! state and cannot install cooling authority on its own. Authoritative state storage, binding,
//! and load/unload diagnostic mapping remain private to the session/transport boundary.

use crate::gpu::pmu_fbq::PmuFanLoadReply;

/// Autonomous PMU `RM_PMU_UNIT_FAN` (`0x12`) load ownership tracked across a GV100 session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PmuFanOwnership {
    /// `FAN_LOAD(true)` has not been acknowledged or was cleanly unloaded via `FAN_LOAD(false)`.
    #[default]
    NotLoaded,
    /// `FAN_LOAD(true)` returned confirmed [`PmuFanLoadReply::AckOk`] for the current cooling
    /// topology.
    Loaded,
    /// `FAN_LOAD(true)` or `FAN_LOAD(false)` ended ambiguously, or the cooling topology changed
    /// while PMU ownership was held; cooling is not confirmed and teardown must still attempt
    /// `FAN_LOAD(false)`.
    LoadUncertain,
}

impl PmuFanOwnership {
    /// Whether PMU fan ownership is held or ambiguous (`Loaded` or `LoadUncertain`).
    ///
    /// While `true`, teardown must issue `FAN_LOAD(false)` (`_nv027074rm`) and direct BAR0 fan
    /// overrides must remain barred until `FAN_LOAD(false)` returns confirmed
    /// [`PmuFanLoadReply::AckOk`].
    #[must_use]
    pub const fn is_held(self) -> bool {
        matches!(self, Self::Loaded | Self::LoadUncertain)
    }

    /// Pure single-rule ownership transition for one `RM_PMU_RPC_ID_FAN_LOAD(load)` outcome
    /// (stock divergence SD-30).
    ///
    /// - [`PmuFanLoadReply::AckOk`]: `load == true` yields [`Self::Loaded`]; `load == false`
    ///   yields [`Self::NotLoaded`].
    /// - [`PmuFanLoadReply::Rejected`]: preserves `self` unchanged across all prior states and
    ///   both directions.
    /// - [`PmuFanLoadReply::Uncertain`]: yields [`Self::LoadUncertain`] across all prior states
    ///   and both directions, retaining an unload obligation even on an ambiguous fresh unload.
    #[must_use]
    pub const fn transition(self, load: bool, reply: PmuFanLoadReply) -> Self {
        match reply {
            PmuFanLoadReply::AckOk => {
                if load {
                    Self::Loaded
                } else {
                    Self::NotLoaded
                }
            }
            PmuFanLoadReply::Rejected(_) => self,
            PmuFanLoadReply::Uncertain(_) => Self::LoadUncertain,
        }
    }

    /// Invalidates a confirmed [`Self::Loaded`] acknowledgement when the active VBIOS cooling
    /// classification or cooler/policy topology changes, preserving held obligations across all
    /// states (`is_held` is invariant; stock divergence SD-30).
    #[must_use]
    pub const fn on_topology_change(self, changed: bool) -> Self {
        if changed && matches!(self, Self::Loaded) {
            Self::LoadUncertain
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PmuFanLoadReply, PmuFanOwnership};

    #[test]
    fn ownership_transition_18_case_matrix() {
        use PmuFanLoadReply::{AckOk, Rejected, Uncertain};
        use PmuFanOwnership::{LoadUncertain, Loaded, NotLoaded};

        assert_eq!(PmuFanOwnership::default(), NotLoaded);
        assert!(!NotLoaded.is_held());
        assert!(Loaded.is_held());
        assert!(LoadUncertain.is_held());

        let replies = [AckOk, Rejected(0x56), Uncertain(0x8000_0065)];
        let rows: [(PmuFanOwnership, bool, [PmuFanOwnership; 3]); 6] = [
            (NotLoaded, true, [Loaded, NotLoaded, LoadUncertain]),
            (Loaded, true, [Loaded, Loaded, LoadUncertain]),
            (LoadUncertain, true, [Loaded, LoadUncertain, LoadUncertain]),
            (NotLoaded, false, [NotLoaded, NotLoaded, LoadUncertain]),
            (Loaded, false, [NotLoaded, Loaded, LoadUncertain]),
            (
                LoadUncertain,
                false,
                [NotLoaded, LoadUncertain, LoadUncertain],
            ),
        ];

        for (prior, load, expected) in rows {
            for (reply, want) in replies.into_iter().zip(expected) {
                let next = prior.transition(load, reply);
                assert_eq!(next, want, "prior={prior:?} load={load} reply={reply:?}");
                assert_eq!(next.is_held(), want != NotLoaded);
            }
        }
    }

    #[test]
    fn topology_change_preserves_held_obligations() {
        use PmuFanOwnership::{LoadUncertain, Loaded, NotLoaded};

        let rows: [(PmuFanOwnership, bool, PmuFanOwnership); 6] = [
            (NotLoaded, false, NotLoaded),
            (NotLoaded, true, NotLoaded),
            (Loaded, false, Loaded),
            (Loaded, true, LoadUncertain),
            (LoadUncertain, false, LoadUncertain),
            (LoadUncertain, true, LoadUncertain),
        ];

        for (prior, changed, want) in rows {
            let next = prior.on_topology_change(changed);
            assert_eq!(next, want, "prior={prior:?} changed={changed}");
            assert_eq!(next.is_held(), prior.is_held());
        }
    }
}
