//! `hardware::device_name` against `rm_get_device_name` of 580.178.04 run under Unicorn
//! (`device_name_vectors.rs`, written by `tools/generate_device_names.py`).

use super::device_name;
use super::device_name_vectors::CASES;
use super::device_names::{DEVICE_NAMES, NAMES};

#[test]
fn every_vector_matches_the_original_lookup() {
    assert!(CASES.len() > 1000);
    for &(device, subvendor, subdevice, want) in CASES {
        assert_eq!(
            device_name(device, subvendor, subdevice),
            want,
            "device {device:#06x} subsystem {subvendor:#06x}:{subdevice:#06x}"
        );
    }
}

#[test]
fn vectors_cover_every_outcome() {
    let generic = |d: u16| {
        DEVICE_NAMES
            .iter()
            .any(|r| r.0 == d && r.1 == 0 && r.2 == 0)
    };
    // An exact row, a device's subsystem-0 row reached through a non-matching pair, a device
    // with no such row ("Unknown"), a device the table does not list, and a legacy "(null)" row.
    assert!(CASES.iter().any(|c| c.1 != 0
        && DEVICE_NAMES
            .iter()
            .any(|r| (r.0, r.1, r.2) == (c.0, c.1, c.2))));
    assert!(CASES
        .iter()
        .any(|c| c.1 == 0xffff && generic(c.0) && c.3 != "Unknown"));
    assert!(CASES
        .iter()
        .any(|c| c.1 == 0xffff && !generic(c.0) && c.3 == "Unknown"));
    assert!(CASES
        .iter()
        .any(|c| !DEVICE_NAMES.iter().any(|r| r.0 == c.0) && c.3 == "Unknown"));
    assert!(CASES.iter().any(|c| c.3 == "(null)"));
    // A row with one subsystem ID zero is an exact row: its device's no-match probe is
    // "Unknown" when the device has no subsystem-0 row.
    assert!(CASES.iter().any(|c| c.1 != 0 && c.2 == 0));
    assert!(CASES.iter().any(|c| c.1 == 0xffff
        && !generic(c.0)
        && DEVICE_NAMES
            .iter()
            .any(|r| r.0 == c.0 && r.1 != 0 && r.2 == 0)));
}

#[test]
fn table_indexes_are_in_range_and_names_are_unique() {
    assert_eq!(DEVICE_NAMES.len(), 6793);
    for row in DEVICE_NAMES.iter() {
        assert!(usize::from(row.3) < NAMES.len());
    }
    for (i, a) in NAMES.iter().enumerate() {
        assert!(!NAMES[i + 1..].contains(a), "{a} listed twice");
    }
}

#[test]
fn known_boards() {
    // GTX 750 Ti reference board, Tesla V100-SXM2-16GB, and a subsystem the tables do not list.
    assert_eq!(
        device_name(0x1380, 0x10de, 0x1380),
        "NVIDIA GeForce GTX 750 Ti"
    );
    assert_eq!(device_name(0x1db1, 0x10de, 0x1212), "Tesla V100-SXM2-16GB");
    assert_eq!(device_name(0x1db1, 0x10de, 0x125a), "GRID V100X-1Q");
    assert_eq!(device_name(0x1339, 0x10de, 0), "Unknown");
}
