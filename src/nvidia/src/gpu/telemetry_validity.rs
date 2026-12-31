//! Lock-free validity for live telemetry shared between the runtime worker and RM readers.

use core::sync::atomic::{AtomicU32, Ordering};

const GPU_SLOT_EMPTY: u32 = u32::MAX;

/// One atomically claimed GPU ID shared by independent telemetry slots.
pub struct GpuSlotKey(AtomicU32);

impl GpuSlotKey {
    pub const fn empty() -> Self {
        Self(AtomicU32::new(GPU_SLOT_EMPTY))
    }

    pub fn load(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Reclaims this slot back to the empty sentinel so a future GPU ID can reuse it.
    pub fn clear(&self) {
        self.0.store(GPU_SLOT_EMPTY, Ordering::Release);
    }
}

/// Finds the slot for `gpu_id` or claims the first empty slot. Sharing this keying rule keeps
/// independently published per-GPU facts on the same Release/Acquire identity protocol.
pub fn find_or_claim_gpu_slot(keys: &[GpuSlotKey], gpu_id: u32) -> Option<usize> {
    if gpu_id == GPU_SLOT_EMPTY {
        return None;
    }
    if let Some(index) = keys.iter().position(|key| key.load() == gpu_id) {
        return Some(index);
    }
    for (index, key) in keys.iter().enumerate() {
        match key
            .0
            .compare_exchange(GPU_SLOT_EMPTY, gpu_id, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return Some(index),
            Err(existing) if existing == gpu_id => return Some(index),
            Err(_) => {}
        }
    }
    None
}

/// Finds a previously claimed slot for `gpu_id`.
pub fn find_gpu_slot(keys: &[GpuSlotKey], gpu_id: u32) -> Option<usize> {
    if gpu_id == GPU_SLOT_EMPTY {
        return None;
    }
    keys.iter().position(|key| key.load() == gpu_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Unread = 0,
    Valid = 1,
    Failed = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    Unreadable,
}

/// Keeps the prior validity when a supplied live sample is below the MCLK floor.
pub const fn sampled_state(previous: State, sample_khz: u32, decoded: State) -> State {
    if sample_khz == 0 || sample_khz >= 400_000 {
        decoded
    } else {
        previous
    }
}

/// State after a readable sample the decoder cannot decode (unsupported route, unlocked PLL):
/// a device whose read already failed stays `Failed` until a successful sample restores `Valid`,
/// so a stale clock is never republished; otherwise it is `Unread` and keeps the seed.
pub const fn undecodable_sample_state(previous: State) -> State {
    match previous {
        State::Failed => State::Failed,
        _ => State::Unread,
    }
}

#[cfg(test)]
#[path = "telemetry_validity_tests.rs"]
mod tests;

#[cfg(test)]
mod clear_tests {
    use super::{find_gpu_slot, find_or_claim_gpu_slot, GpuSlotKey, GPU_SLOT_EMPTY};

    #[test]
    fn gpu_slot_key_clear_preserves_other_owner_and_allows_reuse() {
        let keys = [GpuSlotKey::empty(), GpuSlotKey::empty()];
        assert_eq!(find_or_claim_gpu_slot(&keys, 41), Some(0));
        assert_eq!(find_or_claim_gpu_slot(&keys, 42), Some(1));

        keys[0].clear();
        assert_eq!(keys[0].load(), GPU_SLOT_EMPTY);
        assert_eq!(find_gpu_slot(&keys, 41), None);
        assert_eq!(find_gpu_slot(&keys, 42), Some(1));
        // Existing GPU 42 must keep slot 1 instead of claiming cleared slot 0.
        assert_eq!(find_or_claim_gpu_slot(&keys, 42), Some(1));
        assert_eq!(keys[0].load(), GPU_SLOT_EMPTY);

        // Reclaimed slot 0 can be reused by a new GPU without disturbing slot 1.
        assert_eq!(find_or_claim_gpu_slot(&keys, 43), Some(0));
        assert_eq!(find_gpu_slot(&keys, 43), Some(0));
        assert_eq!(find_gpu_slot(&keys, 42), Some(1));
        assert_eq!(find_or_claim_gpu_slot(&keys, 44), None);
    }
}
