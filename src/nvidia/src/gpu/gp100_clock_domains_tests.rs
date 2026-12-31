extern crate std;

use super::*;
use std::vec;

/// The mask is the 2x domains, no 1x GPC/XBAR/SYS/HUB and no NVDCLK.
#[test]
fn the_domains_are_the_doubled_ones() {
    let bits = [
        MCLK, 0x20, GPC2CLK, LTC2CLK, XBAR2CLK, SYS2CLK, HUB2CLK, 0x4_0000, 0x8_0000, 0x20_0000,
    ];
    assert_eq!(bits.iter().fold(0, |mask, bit| mask | bit), DOMAINS_ALL);
    assert_eq!(DOMAINS_ALL & 0xf, 0);
    assert_eq!(DOMAINS_ALL & 0x10_0000, 0);
    assert_eq!(DOMAINS_PROGRAMMABLE & !DOMAINS_ALL, 0);
    assert_eq!(domains(0), Some(DOMAINS_ALL));
    assert_eq!(domains(1), Some(DOMAINS_PROGRAMMABLE));
    assert_eq!(domains(2), None);
}

#[test]
fn graphics_is_gpc2clk_at_half() {
    assert_eq!(public_domain(1), Some((GPC2CLK, 1, 50)));
    assert_eq!(public_domain(4), Some((MCLK, 1, 100)));
    assert_eq!(public_domain(8), Some((SYS2CLK, 0, 50)));
    assert_eq!(public_domain(2), None);
    // nvidia-smi's view: half of GPC2CLK.
    assert_eq!(BOOST_GPC2_KHZ * 50 / 100, 1_328_500);
    assert_eq!(BASE_GPC2_KHZ * 50 / 100, 1_189_500);
    assert_eq!(doubled(1_328_500), BOOST_GPC2_KHZ);
    assert_eq!(virtual_pstate_index(0x400), Some(2));
    assert_eq!(virtual_pstate_index(0x800), None);
}

/// Upstream's domains info (`nvml_ctrl::clk_domains_info_gp100`) carries the masks and the
/// domain order this module's constants name.
#[test]
fn the_domains_info_carries_these_domains() {
    let mut out = vec![0xa5u8; 10800];
    assert_eq!(
        crate::rmapi::nvml_ctrl::clk_domains_info_gp100(&mut out),
        crate::rmapi::status::OK
    );
    assert_eq!(
        (word(&out, 0x10), word(&out, 0x14)),
        (DOMAINS_ALL, DOMAINS_PROGRAMMABLE)
    );
    assert_eq!(
        (word(&out, 0x34), word(&out, 0x184), word(&out, 0x574)),
        (GPC2CLK, XBAR2CLK, SYS2CLK)
    );
}

fn word(out: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(out[offset..offset + 4].try_into().unwrap())
}

// The P0 status entries check (domain order of `0x20809019` against
// `gp100_operating_point::DOMAINS` / `STOCK_MAX_KHZ`) moves with the
// operating-point stage; it needs the guard, RTOS and replay modules.

#[test]
fn a060_and_the_units_carry_the_domains() {
    let mut a060 = vec![0xa5u8; 28];
    assert!(pstates_a060(&mut a060));
    assert_eq!(word(&a060, 0x10), 0x0029_f010);
    assert!(!pstates_a060(&mut [0u8; 27]));
    let mut units = vec![0xa5u8; UNITS_BYTES];
    assert!(units_info(&mut units));
    let domain = |i: usize| word(&units, UNITS_FIRST + i * UNIT_STRIDE + 12);
    let domains: vec::Vec<u32> = (0..UNITS.len()).map(domain).collect();
    let gpc = domains.iter().filter(|&&d| d == GPC2CLK).count();
    assert_eq!(gpc, 6);
    assert_eq!(domains[6..], [LTC2CLK, XBAR2CLK, SYS2CLK]);
    assert_eq!(word(&units, UNITS_FIRST + UNITS.len() * UNIT_STRIDE), 0);
    assert!(!units_info(&mut vec![0u8; UNITS_BYTES - 1]));
}

/// The clocks shown for a held rung are half of its GPC2, XBAR2 and SYS2 clocks.
#[test]
fn the_shown_clocks_are_half_the_rung_s() {
    let rung = [2_379_000, 2_379_000, 2_328_000, 2_151_000];
    assert_eq!(shown_clocks(Some(rung)), [1_189_500, 1_189_500, 1_075_500]);
    assert_eq!(doubled(shown_clocks(Some(rung))[2]), 2_151_000);
    assert_eq!(shown_clocks(None), [0; 3]);
}
