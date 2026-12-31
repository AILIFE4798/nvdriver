//! Golden text for `/proc/driver/nvidia-uvm` against stock 580's format strings
//! (`uvm_gpu.c` `gpu_info_print_common`, `init_parent_procfs_dir`, `init_procfs_dirs`).
extern crate std;

use super::gpu_slots::{GpuSlots, Pending};
use super::procfs::*;
use std::format;
use std::string::String;
use std::vec;

const UUID: [u8; 16] = [
    0x6f, 0x0b, 0xb2, 0xa8, 0x1c, 0x3d, 0x4e, 0x5f, 0x80, 0x91, 0xa2, 0xb3, 0xc4, 0xd5, 0xe6, 0xf7,
];
const UUID_TEXT: &str = "6f0bb2a8-1c3d-4e5f-8091-a2b3c4d5e6f7";

fn info_text(info: &GpuInfo) -> String {
    let mut out = [0u8; INFO_TEXT_MAX];
    let n = format_gpu_info(info, &mut out);
    String::from_utf8(out[..n].to_vec()).unwrap()
}

fn c_str(bytes: &[u8]) -> &str {
    let end = bytes.iter().position(|&b| b == 0).expect("NUL-terminated");
    core::str::from_utf8(&bytes[..end]).unwrap()
}

/// `uvm_gpu_id_from_sub_processor_index(slot, 0)`: CPU is 0, parent slot `i` starts at
/// `1 + 8 * i`.
#[test]
fn gpu_id_value_follows_sub_processor_layout() {
    assert_eq!(gpu_id_value(0), 1);
    assert_eq!(gpu_id_value(1), 9);
    assert_eq!(gpu_id_value(31), 249);
}

/// The lines stock prints without `uvm_enable_debug_procfs`, minus `ecc`, with a GPU that
/// has no NUMA affinity (`dev_to_node` -1).
#[test]
fn info_matches_stock_format_without_numa_node() {
    let text = info_text(&GpuInfo {
        id_value: 1,
        uuid: UUID,
        retained_count: 1,
        closest_cpu_numa_node: -1,
    });
    let expected = format!(
        "GPU ID 1: GPU-{UUID_TEXT} GI-{UUID_TEXT}\n\
         retained_count                         1\n\
         nvlink status and recovery             disabled\n\
         closest_cpu_numa_node                  n/a\n"
    );
    assert_eq!(text, expected);
}

#[test]
fn info_matches_stock_format_with_numa_node() {
    let text = info_text(&GpuInfo {
        id_value: 9,
        uuid: UUID,
        retained_count: 12,
        closest_cpu_numa_node: 1,
    });
    let expected = format!(
        "GPU ID 9: GPU-{UUID_TEXT} GI-{UUID_TEXT}\n\
         retained_count                         12\n\
         nvlink status and recovery             disabled\n\
         closest_cpu_numa_node                  1\n"
    );
    assert_eq!(text, expected);
}

/// Every value column starts at column 39, as in stock's format strings.
#[test]
fn info_value_column_is_39() {
    let text = info_text(&GpuInfo {
        id_value: 1,
        uuid: UUID,
        retained_count: 3,
        closest_cpu_numa_node: 0,
    });
    for line in text.lines().skip(1) {
        let value = line.rfind(' ').unwrap() + 1;
        assert_eq!(value, 39, "{line:?}");
    }
}

/// The widest output fits `INFO_TEXT_MAX`, and a short buffer truncates without panicking.
#[test]
fn info_fits_buffer_and_truncates() {
    let widest = GpuInfo {
        id_value: u32::MAX,
        uuid: [0xff; 16],
        retained_count: u64::MAX,
        closest_cpu_numa_node: i32::MIN,
    };
    let text = info_text(&widest);
    assert!(text.ends_with("closest_cpu_numa_node                  -2147483648\n"));
    assert!(text.contains("retained_count                         18446744073709551615\n"));
    assert!(text.len() < INFO_TEXT_MAX);
    let full = text.as_bytes();
    for cap in 0..full.len() {
        let mut short = vec![0u8; cap];
        let n = format_gpu_info(&widest, &mut short);
        assert_eq!(n, cap);
        assert_eq!(&short[..], &full[..cap]);
    }
}

/// `init_parent_procfs_dir` and `init_procfs_dirs`: `gpus/GPU-<uuid>/0`, with the symlinks
/// `gpus/<id>` and `gpus/GI-<uuid>` to `GPU-<uuid>/0`.
#[test]
fn entry_names_match_stock() {
    let mut names = EntryNames::EMPTY;
    names.write(0, &UUID);
    assert_eq!(c_str(&names.parent_dir), format!("GPU-{UUID_TEXT}"));
    assert_eq!(c_str(&names.gpu_dir), "0");
    assert_eq!(c_str(&names.id_link), "1");
    assert_eq!(c_str(&names.instance_link), format!("GI-{UUID_TEXT}"));
    assert_eq!(c_str(&names.link_target), format!("GPU-{UUID_TEXT}/0"));
    names.write(31, &[0xab; 16]);
    assert_eq!(c_str(&names.id_link), "249");
    assert_eq!(
        c_str(&names.link_target),
        "GPU-abababab-abab-abab-abab-abababababab/0"
    );
    // The buffer is reused: a shorter name keeps no bytes of the longer one before it.
    names.parent_dir.fill(b'x');
    names.write(0, &UUID);
    assert_eq!(c_str(&names.id_link), "1");
    assert!(names.id_link[1..].iter().all(|&b| b == 0));
    assert!(names.parent_dir[40..].iter().all(|&b| b == 0));
}

const UUID_B: [u8; 16] = [0x11; 16];
const UUID_C: [u8; 16] = [0x22; 16];

// The parent slots and retain counts are `uvm::gpu_slots::GpuSlots` (tested there); these
// tests cover the procfs publication state it carries.

/// A first retain that the caller publishes at once.
fn first(slots: &mut GpuSlots, uuid: &[u8; 16]) -> usize {
    let slot = slots.retain(uuid).expect("a free parent slot");
    assert_eq!(slots.retains(slot), 1, "expected a first retain");
    slots.set_published(slot);
    slot
}

#[test]
fn first_two_retained_gpus_get_ids_one_and_nine_independent_of_minor() {
    let mut slots = GpuSlots::new();
    let mut names = EntryNames::EMPTY;
    for (uuid, expected_slot, expected_id) in [(&UUID, 0, "1"), (&UUID_B, 1, "9")] {
        let slot = first(&mut slots, uuid);
        assert_eq!(slot, expected_slot);
        names.write(slot as u8, uuid);
        assert_eq!(c_str(&names.id_link), expected_id);
    }
}

/// A GPU whose entries were skipped (a foreign tree owns the path) or failed holds its slot
/// and count but no entries: it is offered for publication, not removed or updated, and is
/// not published until its entries exist.
#[test]
fn unpublish_all_makes_every_retained_gpu_pending_again() {
    let mut slots = GpuSlots::new();
    let a = first(&mut slots, &UUID);
    let b = first(&mut slots, &UUID_B);
    assert_eq!(slots.pending(0), None);
    slots.unpublish_all();
    let pending = |slots: &GpuSlots, from| slots.pending(from).map(|p| p.slot);
    assert_eq!(pending(&slots, 0), Some(a));
    assert_eq!(pending(&slots, a + 1), Some(b));
    // The count survives, and a later release is not a release of entries.
    assert!(!slots.is_published(b));
    slots.release(&UUID_B);
    assert_eq!(slots.retains(b), 0);
    assert_eq!(slots.retain(&UUID), Some(a));
    assert_eq!(slots.retains(a), 2);
    assert!(!slots.is_published(a));
    // Entries made again after the stock module is gone.
    slots.set_published(a);
    assert_eq!(slots.pending(0), None);
}

#[test]
fn unpublished_retains_are_pending_until_published() {
    let mut slots = GpuSlots::new();
    let a = slots.retain(&UUID).expect("first retain");
    let b = first(&mut slots, &UUID_B);
    assert_eq!(
        slots.pending(0),
        Some(Pending {
            slot: a,
            uuid: UUID,
            count: 1
        })
    );
    // Another VA space retains the pending GPU: its count rises but nothing is published.
    assert_eq!(slots.retain(&UUID), Some(a));
    assert!(!slots.is_published(a));
    assert_eq!(slots.pending(0).map(|p| (p.slot, p.count)), Some((a, 2)));
    // Publishing it leaves nothing pending; the published GPU `b` was never listed.
    assert_eq!(slots.pending(a + 1), None);
    slots.set_published(a);
    assert_eq!(slots.pending(0), None);
    slots.release(&UUID);
    assert_eq!((slots.retains(a), slots.is_published(a)), (1, true));
    slots.release(&UUID_B);
    assert_eq!((slots.retains(b), slots.is_published(b)), (0, false));
}

/// A retain that never had entries stays unpublished through its releases, so no entry is
/// removed (and the live-entry count of the C side is not decremented) for it.
#[test]
fn releasing_an_unpublished_gpu_reports_no_entries() {
    let mut slots = GpuSlots::new();
    let slot = slots.retain(&UUID).expect("first retain");
    assert_eq!(slots.retain(&UUID), Some(slot));
    slots.release(&UUID);
    assert_eq!((slots.retains(slot), slots.is_published(slot)), (1, false));
    slots.release(&UUID);
    assert_eq!((slots.retains(slot), slots.is_published(slot)), (0, false));
    assert_eq!(slots.pending(0), None);
}

/// A freed slot's next GPU starts unpublished, even when the previous holder had entries.
#[test]
fn a_reused_slot_starts_unpublished() {
    let mut slots = GpuSlots::new();
    let slot = first(&mut slots, &UUID);
    slots.release(&UUID);
    assert!(!slots.is_published(slot));
    assert_eq!(slots.retain(&UUID_B), Some(slot));
    assert!(!slots.is_published(slot));
    assert_eq!(slots.pending(0).map(|p| p.uuid), Some(UUID_B));
}

/// `pending` walks the slots in order from `from`, so a failed publication is tried once per
/// pass.
#[test]
fn pending_lists_unpublished_gpus_in_slot_order() {
    let mut slots = GpuSlots::new();
    for uuid in [&UUID, &UUID_B, &UUID_C] {
        assert!(slots.retain(uuid).is_some());
    }
    slots.set_published(1);
    assert_eq!(slots.pending(0).map(|p| p.slot), Some(0));
    assert_eq!(slots.pending(1).map(|p| p.slot), Some(2));
    assert_eq!(slots.pending(3), None);
    assert_eq!(slots.pending(usize::MAX), None);
}
