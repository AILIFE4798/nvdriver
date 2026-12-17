//! Global UVM parent GPU indices for unpartitioned devices. Callers serialize access.

use crate::le;

/// `UVM_PARENT_ID_MAX_GPUS` in the 580 driver.
pub const PARENT_SLOTS: usize = 32;

#[derive(Clone, Copy)]
struct ParentSlot {
    uuid: [u8; 16],
    retains: u64,
}

/// The parent indices assigned by `find_unused_gpu_id` (`uvm_gpu.c`). A slot belongs to the GPU
/// (its UUID, as `uvm_gpu_get_by_uuid` finds it), not to the RM device minor: RM can retire a
/// minor and give it to another GPU while a UVM file still holds the old registration, and the
/// replacement then gets an index of its own instead of sharing the old one.
pub struct GpuSlots {
    slots: [ParentSlot; PARENT_SLOTS],
}

impl Default for GpuSlots {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSlots {
    pub const fn new() -> Self {
        Self {
            slots: [ParentSlot {
                uuid: [0; 16],
                retains: 0,
            }; PARENT_SLOTS],
        }
    }

    /// Parent GPU index assigned to this GPU while it is retained.
    pub fn slot(&self, uuid: &[u8; 16]) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.retains != 0 && le::idx::eq(&slot.uuid, uuid))
    }

    /// Reuse the existing index, or allocate the lowest free one.
    pub fn retain(&mut self, uuid: &[u8; 16]) -> Option<usize> {
        if let Some(index) = self.slot(uuid) {
            let slot = &mut self.slots[index];
            slot.retains = slot.retains.checked_add(1)?;
            return Some(index);
        }

        let index = self.slots.iter().position(|slot| slot.retains == 0)?;
        self.slots[index] = ParentSlot {
            uuid: *uuid,
            retains: 1,
        };
        Some(index)
    }

    /// The last release makes the index available for another GPU.
    pub fn release(&mut self, uuid: &[u8; 16]) {
        if let Some(index) = self.slot(uuid) {
            self.slots[index].retains -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GpuSlots, PARENT_SLOTS};

    fn uuid(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn parent_slot_is_reused_lowest_first_after_last_release() {
        let mut slots = GpuSlots::new();
        assert_eq!(slots.retain(&uuid(3)), Some(0));
        assert_eq!(slots.retain(&uuid(7)), Some(1));
        assert_eq!(slots.retain(&uuid(3)), Some(0));
        slots.release(&uuid(3));
        assert_eq!(slots.slot(&uuid(3)), Some(0));
        assert_eq!(slots.retain(&uuid(9)), Some(2));

        slots.release(&uuid(7));
        slots.release(&uuid(3));
        assert_eq!(slots.slot(&uuid(3)), None);
        assert_eq!(slots.retain(&uuid(10)), Some(0));
        assert_eq!(slots.retain(&uuid(11)), Some(1));
        assert_eq!(slots.slot(&uuid(9)), Some(2));
    }

    #[test]
    fn full_parent_slot_table_still_retains_existing_gpu() {
        let mut slots = GpuSlots::new();
        for index in 0..PARENT_SLOTS {
            assert_eq!(slots.retain(&uuid(index as u8 + 1)), Some(index));
        }
        let extra = uuid(PARENT_SLOTS as u8 + 1);
        assert_eq!(slots.retain(&extra), None);
        assert_eq!(slots.slot(&extra), None);
        assert_eq!(slots.retain(&uuid(4)), Some(3));
        slots.release(&uuid(4));
        assert_eq!(slots.retain(&extra), None);
        slots.release(&uuid(4));
        assert_eq!(slots.retain(&extra), Some(3));
    }

    /// RM retires a minor and gives it to another GPU while the old UVM file still holds its
    /// registration: the replacement gets its own index, so no index reports two UUIDs, and
    /// releasing one never touches the other.
    #[test]
    fn replacement_gpu_on_a_reused_minor_gets_its_own_slot() {
        let (old, new) = (uuid(0xa1), uuid(0xb2));
        let mut slots = GpuSlots::new();
        assert_eq!(slots.retain(&old), Some(0));
        assert_eq!(slots.retain(&new), Some(1));
        assert_eq!(slots.slot(&old), Some(0));
        assert_eq!(slots.slot(&new), Some(1));
        slots.release(&old);
        assert_eq!(slots.slot(&old), None);
        assert_eq!(slots.slot(&new), Some(1));
        // The freed index goes to the next GPU, never to a holder of another UUID.
        assert_eq!(slots.retain(&uuid(0xc3)), Some(0));
        slots.release(&new);
        assert_eq!(slots.slot(&new), None);
        assert_eq!(slots.slot(&uuid(0xc3)), Some(0));
    }

    /// The same GPU registered again (another file, another minor after a re-add) shares its index.
    #[test]
    fn the_same_gpu_keeps_one_slot_across_registrations() {
        let gpu = uuid(0x44);
        let mut slots = GpuSlots::new();
        assert_eq!(slots.retain(&gpu), Some(0));
        assert_eq!(slots.retain(&gpu), Some(0));
        slots.release(&gpu);
        assert_eq!(slots.slot(&gpu), Some(0));
        slots.release(&gpu);
        assert_eq!(slots.slot(&gpu), None);
    }
}
