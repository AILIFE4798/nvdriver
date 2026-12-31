//! GP100 (Tesla P100): the clock domains as NVIDIA's 580 driver answers them on both P100s.
//!
//! NVIDIA's driver gives GP100 the doubled ("2x") clock domains, and NVML scales by them: the
//! public graphics clock maps to GPC2CLK at 50 % (`0x20809064`), so nvidia-smi shows half of
//! every GPC2CLK value and sends twice the MHz it is given (`-ac 715,1113` sends 2227 in
//! `0x2080e0a6`). Answering the 1x domains instead made NVML show 2379 for 1189 and send 1113
//! for 1113 (card test 2026-12-05).
//!
//! Domain bits: `NV2080_CTRL_CLK_DOMAIN_LEGACY_*` in NVIDIA's public nvgpu sources
//! (`include/nvgpu/pmu/clk/clk.h`): 0x10 MCLK, 0x20 HOSTCLK, 0x1000 GPC2CLK, 0x2000 LTC2CLK,
//! 0x4000 XBAR2CLK, 0x8000 SYS2CLK, 0x10000 HUB2CLK, 0x40000 UTILSCLK, 0x80000 PWRCLK,
//! 0x200000 PCIEGENCLK. The values are the parity3 recordings of NVIDIA's driver (whole
//! answers, the same on both cards and every call).

/// `NV2080_CTRL_CLK_DOMAIN_LEGACY_*`.
pub const MCLK: u32 = 0x10;
pub const GPC2CLK: u32 = 0x1000;
pub const LTC2CLK: u32 = 0x2000;
pub const XBAR2CLK: u32 = 0x4000;
pub const SYS2CLK: u32 = 0x8000;
pub const HUB2CLK: u32 = 0x1_0000;

/// `0x20809001` (clock domains), type 0 (all): MCLK, HOSTCLK, GPC2CLK, LTC2CLK, XBAR2CLK,
/// SYS2CLK, HUB2CLK, UTILSCLK, PWRCLK, PCIEGENCLK. Recorded.
pub const DOMAINS_ALL: u32 = 0x002d_f030;
/// Type 1 (programmable only): the word NVIDIA's `0x20809019` answer carries next to
/// `DOMAINS_ALL` (offset 0x14; the word at 0x10 is `DOMAINS_ALL`). `0x20809001` with type 1
/// itself was not recorded.
pub const DOMAINS_PROGRAMMABLE: u32 = 0x0029_f000;

/// `0x20809001`: the mask for a domain type (0 all, 1 programmable; None: other types).
pub const fn domains(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(DOMAINS_ALL),
        1 => Some(DOMAINS_PROGRAMMABLE),
        _ => None,
    }
}

/// `0x20809064` (public domain to clock domain): (clock domain, flags, percent) for a public
/// domain (1 graphics, 4 memory, 8 video). Recorded: graphics GPC2CLK at 50 %, memory MCLK at
/// 100 %, video SYS2CLK at 50 % with flags 0.
pub const fn public_domain(public: u32) -> Option<(u32, u32, u32)> {
    match public {
        0x1 => Some((GPC2CLK, 1, 50)),
        0x4 => Some((MCLK, 1, 100)),
        0x8 => Some((SYS2CLK, 0, 50)),
        _ => None,
    }
}

/// `0x2080a026` (virtual pstate info): the index NVIDIA answers for a virtual pstate. Only
/// `0x400` (boost, index 2: vpstate 2 holds GPC2CLK 2657 in
/// `nvml_ctrl::perf_vpstates_info_gp100`) was recorded; None for the others (the shared
/// answer stays).
pub const fn virtual_pstate_index(vpstate: u32) -> Option<u8> {
    match vpstate {
        0x400 => Some(2),
        _ => None,
    }
}

/// `0x2080a026`: GPC2CLK of the rated boost and base points (kHz), and the memory clock
/// (kHz) NVIDIA answers for every virtual pstate (recorded for `0x400`: 2657000 and 715000;
/// the base 2379000 is vpstate 0's GPC2CLK, nvidia-smi's default 1189 MHz).
pub const BOOST_GPC2_KHZ: u32 = 2_657_000;
pub const BASE_GPC2_KHZ: u32 = 2_379_000;
pub const VPSTATE_MCLK_KHZ: u32 = 715_000;

/// `0x20809004` (clock info) for a 2x domain: the live clock, doubled (kHz; 0 unknown, which
/// a single query answers NOT_SUPPORTED, as for the 1x domains). GPC2CLK is the rung the plan
/// holds (`live_gpc_khz` is half of it); without the plan it is unknown.
pub const fn doubled(live_khz: u32) -> u32 {
    live_khz.saturating_mul(2)
}

/// The clocks nvidia-smi shows for the rung the plan holds (kHz of the 1x clocks: half of the
/// rung's doubled clocks): GPC, XBAR, SYS. The rung's clocks are in
/// `gp100_operating_point::DOMAINS` order (GPC2, XBAR2, LTC2, SYS2); `0x20809004` doubles them
/// back (`doubled`), and the video clock is SYS2CLK at 50 % (`public_domain`). None (no rung
/// held): all 0, unknown.
pub const fn shown_clocks(held: Option<[u32; 4]>) -> [u32; 3] {
    match held {
        Some(clocks) => [clocks[0] / 2, clocks[1] / 2, clocks[3] / 2],
        None => [0; 3],
    }
}

fn put_words(out: &mut [u8], words: &[(usize, u32)]) {
    for &(offset, word) in words {
        crate::le::idx::put_u32_opaque(out, offset, word);
    }
}

/// `0x2080a060` (28 bytes): NVIDIA's answer. Word 4 is the P-state clock domain mask (MCLK and
/// the programmable domains, `DOMAINS_PROGRAMMABLE`); the other words' meaning is not known
/// from public sources.
pub const PSTATES_A060_WORDS: [(usize, u32); 6] = [
    (0x00, 0x27),
    (0x04, 0x1),
    (0x08, 0x1_0e00),
    (0x0c, 0x7),
    (0x10, MCLK | DOMAINS_PROGRAMMABLE),
    (0x18, 0x1010),
];

/// `0x2080a060` into `out` (zeroed first); false when shorter than 28 bytes.
pub fn pstates_a060(out: &mut [u8]) -> bool {
    if out.len() < 28 {
        return false;
    }
    crate::le::idx::zero(out);
    put_words(out, &PSTATES_A060_WORDS);
    true
}

/// `0x208090b0` (928 bytes): NVIDIA's answer, a header and nine units, six on GPC2CLK and one
/// each on LTC2CLK, XBAR2CLK and SYS2CLK. Only the domain bits are known from public sources;
/// the other words are the recorded ones (the same on both cards). Per unit: words 0, 1, 4,
/// the domain; words 2 and 5 are `UNIT_WORDS`.
pub const UNITS_HEADER: [(usize, u32); 7] = [
    (0x00, 0x1),
    (0x04, 0x1ff),
    (0x08, 0x5000_0440),
    (0x0c, 0x2710),
    (0x10, 0x6_ddd0),
    (0x14, 0x1ff),
    (0x18, 0x1c0),
];
pub const UNITS_FIRST: usize = 0x20;
pub const UNIT_STRIDE: usize = 0x1c;
pub const UNIT_WORDS: [u32; 2] = [0x1_0195, 0x032a_000a];
pub const UNITS: [[u32; 4]; 9] = [
    [0x1003_0101, 0x100, 0x000e_0600, GPC2CLK],
    [0x1004_0101, 0x100, 0x010e_0601, GPC2CLK],
    [0x1005_0101, 0x100, 0x020e_0602, GPC2CLK],
    [0x1006_0101, 0x100, 0x030e_0603, GPC2CLK],
    [0x1007_0101, 0x100, 0x040e_0604, GPC2CLK],
    [0x1008_0101, 0x100, 0x050e_0605, GPC2CLK],
    [0x1001_0101, 0x101, 0x060e_0607, LTC2CLK],
    [0x1002_0101, 0x101, 0x070e_0607, XBAR2CLK],
    [0x1000_0101, 0x101, 0x080e_0607, SYS2CLK],
];
pub const UNITS_BYTES: usize = 928;

/// `0x208090b0` into `out` (zeroed first); false when shorter than `UNITS_BYTES`.
pub fn units_info(out: &mut [u8]) -> bool {
    if out.len() < UNITS_BYTES {
        return false;
    }
    crate::le::idx::zero(out);
    put_words(out, &UNITS_HEADER);
    for (index, unit) in UNITS.iter().enumerate() {
        let at = UNITS_FIRST + index * UNIT_STRIDE;
        put_words(
            out,
            &[
                (at, unit[0]),
                (at + 4, unit[1]),
                (at + 8, UNIT_WORDS[0]),
                (at + 12, unit[3]),
                (at + 16, unit[2]),
                (at + 20, UNIT_WORDS[1]),
            ],
        );
    }
    true
}

#[cfg(test)]
#[path = "gp100_clock_domains_tests.rs"]
mod tests;
