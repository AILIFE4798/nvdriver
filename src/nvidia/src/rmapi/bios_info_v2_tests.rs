//! `nvml_ctrl::bios_info_v2_with_version` (`0x20800810` on the native path) against the
//! original `_nv057395rm` run under Unicorn (`bios_info_v2_vectors.rs`, written by
//! `tools/generate_bios_info_v2_oracle.py`).

use super::bios_info_v2_vectors::CASES;
use super::nvml_ctrl::{bios_info_v2_entry, bios_info_v2_with_version};
use super::status;

fn params(count: u32, indices: &[u32]) -> [u8; 124] {
    let mut p = [0u8; 124];
    p[0..4].copy_from_slice(&count.to_le_bytes());
    for (i, &index) in indices.iter().take(15).enumerate() {
        p[4 + 8 * i..8 + 8 * i].copy_from_slice(&index.to_le_bytes());
        p[8 + 8 * i..12 + 8 * i].copy_from_slice(&(0xa5a5_0000u32 + i as u32).to_le_bytes());
    }
    p
}

#[test]
fn every_vector_matches_the_original_handler() {
    assert!(CASES.len() >= 90);
    for &(version, oem, count, indices, want_status, want_data) in CASES {
        let mut p = params(count, indices);
        let got = bios_info_v2_with_version(Some((version, oem)), &mut p);
        assert_eq!(got.0, want_status, "count {count:#x} indices {indices:x?}");
        for (i, want) in want_data.iter().enumerate() {
            let at = 8 + 8 * i;
            let data = u32::from_le_bytes(p[at..at + 4].try_into().unwrap());
            assert_eq!(
                data, *want,
                "count {count:#x} indices {indices:x?} entry {i}"
            );
        }
        let unchanged = params(count, indices);
        assert_eq!(p[0..4], unchanged[0..4]);
        for i in 0..15 {
            assert_eq!(p[4 + 8 * i..8 + 8 * i], unchanged[4 + 8 * i..8 + 8 * i]);
        }
    }
}

#[test]
fn vectors_cover_the_branches() {
    // Count refused, both public indices, an internal index, a refused index followed by a
    // good one (status kept), and a count shorter than the list.
    assert!(CASES.iter().any(|c| c.2 == 0 && c.4 == 0x1f));
    assert!(CASES.iter().any(|c| c.2 == 16 && c.4 == 0x1f));
    assert!(CASES.iter().any(|c| c.2 == 15 && c.4 == 0));
    assert!(CASES
        .iter()
        .any(|c| c.3 == [0, 2, 1] && c.4 == 0x1f && c.5[2] == u32::from(c.1)));
    assert!(CASES.iter().any(|c| (c.2 as usize) < c.3.len()));
    assert!(CASES.iter().any(|c| c.3 == [11]));
}

#[test]
fn short_buffer_is_refused_and_public_indices_have_no_status() {
    let mut short = [0u8; 123];
    assert_eq!(
        bios_info_v2_with_version(Some((0x8600_3a00, 4)), &mut short),
        status::INVALID_PARAM_STRUCT
    );
    assert_eq!(
        bios_info_v2_entry(0x8600_3a00, 4, 0),
        (Some(0x8600_3a00), None)
    );
    assert_eq!(bios_info_v2_entry(0x8600_3a00, 4, 1), (Some(4), None));
}

#[test]
fn an_unread_vbios_is_invalid_state_with_the_list_untouched() {
    // OBJVBIOS absent in `_nv057395rm`: before activation has read the VBIOS.
    let mut p = params(2, &[0, 1]);
    let before = p;
    assert_eq!(
        bios_info_v2_with_version(None, &mut p),
        status::INVALID_STATE
    );
    assert_eq!(p, before);
    let mut short = [0u8; 123];
    assert_eq!(
        bios_info_v2_with_version(None, &mut short),
        status::INVALID_PARAM_STRUCT
    );
}
