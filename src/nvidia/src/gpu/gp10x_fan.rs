//! GP102 PMU fan cooler and fan policy payloads (`UNIT_FAN = 0x12`), built from VBIOS tables.
//!
//! Evidence:
//! - `NVIDIA/open-gpu-doc` `BIOS-Information-Table.html`: BIT `P` v2 `+0x58` (Fan Cooler), `+0x5c` (Fan Policy)
//! - `CTCaer/switch-l4t-kernel-nvgpu@1ae0167` `gpmuifboardobj.h`: `NV_PMU_RPC_ID_FAN_BOARD_OBJ_GRP_CMD`, E32 headers
//! - Nouveau `nvkm/subdev/bios/{fan,gpio}.c` & `nvkm/subdev/therm/gm107.c`: Fan Cooler v1.0, DCB GPIO v4.1, `0x10eb10`
//! - Original-driver mmiotrace (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`:
//!   L177261-L177264 register preconditions; L779229-L779518 class 0x16; L780056-L780353 class 0x17;
//!   L780420-L780690 load; L1110730-L1110995 unload)

use super::{
    dcb_gpio::{find_dcb41_gpio_by_func_with, find_dcb41_gpio_table_with},
    fan_cooler::{
        policy_curve::{
            write_fan_policy_curve, FanPolicyCurvePoint, FAN_POLICY_CURVE_BYTES,
            FAN_POLICY_CURVE_OFFSET,
        },
        rom_percent_q16,
    },
    gp107_voltage::le24,
    gp10x_mclk_p0::PCI_ID_GTX_1080_TI,
    pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use crate::le::idx;
use nv_rs_abi::NvStatus;

pub const UNIT_FAN: u8 = 0x12;
pub const FUNC_LOAD: u8 = 0x01;
pub const LOAD_RPC_BYTES: usize = 0x14;

pub const CLASS_COOLER: u8 = 0x16;
pub const COOLER_SURFACE_OFFSET: u32 = 0x01_0650;
pub const COOLER_HEADER_BYTES: usize = 0x10;
pub const COOLER_OBJECT_BYTES: usize = 0x50;
pub const COOLER_GROUP_BYTES: usize = COOLER_HEADER_BYTES + 32 * COOLER_OBJECT_BYTES;
pub const COOLER_SCRATCH_BYTES: usize = COOLER_OBJECT_BYTES;

pub const CLASS_POLICY: u8 = 0x17;
pub const POLICY_SURFACE_OFFSET: u32 = 0x01_1060;
pub const POLICY_HEADER_BYTES: usize = 0x10;
pub const POLICY_OBJECT_BYTES: usize = 0x70;
pub const POLICY_GROUP_BYTES: usize = POLICY_HEADER_BYTES + 32 * POLICY_OBJECT_BYTES;
pub const POLICY_SCRATCH_BYTES: usize = POLICY_OBJECT_BYTES;

pub const PWM_CONFIG_REG: u32 = 0x0010_eb10;
pub const EXPECTED_PWM_CONFIG: u32 = 0x1900_03e8;
pub const PWM_PERIOD_MASK: u32 = 0x1fff;
pub const THERM_REF_REG: u32 = 0x0002_04b0;
pub const EXPECTED_THERM_REF: u32 = 0x0000_0060;

const BIT_P_FAN_COOLER_PTR: usize = 0x58;
const BIT_P_FAN_POLICY_PTR: usize = 0x5c;
const VBIOS_COOLER_VERSION: u8 = 0x10;
const VBIOS_COOLER_HEADER_BYTES: usize = 4;
const VBIOS_COOLER_ENTRY_BYTES: usize = 0x1a;
const VBIOS_POLICY_VERSION: u8 = 0x10;
const VBIOS_POLICY_HEADER_BYTES: usize = 5;
const VBIOS_POLICY_ENTRY_BYTES: usize = 0x35;

const COOLER_TYPE_NONE: u8 = 0x00;
const COOLER_TYPE_ACTIVE_PWM_TACH_CORR: u8 = 0x02;
const POLICY_TYPE_NONE: u8 = 0x00;
const POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM: u8 = 0x01;

const DCB_GPIO_FUNC_FAN: u8 = 0x09;
const PWM_SOURCE_SCI_FAN: u32 = 0x0a;
const SCI_FAN_CLOCK_HZ: u32 = 27_000_000;
const COOLER_SCALING_UNITY_SFXP4_12: u16 = 0x1000;

/// Reason for a clean refusal, returned as `Err`. Callers that record it store `reason as u32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FanRefusal {
    UnsupportedDevice = 1,
    RegisterMismatch = 2,
    BitOrTableHeader = 3,
    CoolerEntry = 4,
    DcbGpio = 5,
    PolicyEntry = 6,
    FanStopUnsupported = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoolerEntry {
    cooler_type: u8,
    pwm_min_pct: u8,
    pwm_max_pct: u8,
    tach_rate: u8,
    tach_pin: u8,
    pwm_inverted: bool,
    pwm_period: u32,
    therm_ref: u32,
    rpm_min: u16,
    rpm_max: u16,
    prop_gain: u16,
    max_fan_hold_ms: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PolicyEntry {
    policy_type: u8,
    cooler_idx: u8,
    sampling_period_ms: u16,
    iir_gain_min: u16,
    iir_gain_max: u16,
    iir_gain_short_term: u16,
    iir_long_term_sampling_ratio: u8,
    iir_filter_power: u8,
    iir_filter_width_upper: i16,
    iir_filter_width_lower: i16,
    pwm_low_pct: u8,
    pwm_mid_pct: u8,
    pwm_high_pct: u8,
    tj_low: i16,
    rpm_low: u16,
    tj_mid: i16,
    rpm_mid: u16,
    tj_high: i16,
    rpm_high: u16,
    fan_stop_power_topology_idx: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanTables {
    cooler: CoolerEntry,
    policy: PolicyEntry,
}

pub fn is_supported_device(pci_id: u32) -> bool {
    pci_id == PCI_ID_GTX_1080_TI
}

pub fn registers_match(pwm_cfg0: u32, therm_ref: u32) -> bool {
    pwm_cfg0 == EXPECTED_PWM_CONFIG && therm_ref == EXPECTED_THERM_REF
}

fn sfxp11_5_to_24_8(raw: i16) -> i32 {
    i32::from(raw) << 3
}

/// DCB 4.x header and GPIO table pointer, validated by the shared DCB 4.1 reader.
fn dcb_gpio_table_off(rom: &[u8]) -> Result<usize, FanRefusal> {
    let mut read = |off: usize| rom.get(off).copied();
    find_dcb41_gpio_table_with(rom.len(), &mut read)
        .flatten()
        .ok_or(FanRefusal::DcbGpio)
}

fn bit_perf_table<'a>(rom: &'a [u8], token: &[u8], ptr_off: usize) -> Result<&'a [u8], FanRefusal> {
    if ptr_off + 4 > token.len() {
        return Err(FanRefusal::BitOrTableHeader);
    }
    let offset = idx::u32(token, ptr_off) as usize;
    rom.get(offset..)
        .filter(|_| offset != 0)
        .ok_or(FanRefusal::BitOrTableHeader)
}

impl FanTables {
    #[inline(never)]
    pub fn from_rom(
        rom: &[u8],
        pci_id: u32,
        pwm_cfg0: u32,
        therm_ref: u32,
    ) -> Result<Self, FanRefusal> {
        if !is_supported_device(pci_id) {
            return Err(FanRefusal::UnsupportedDevice);
        }
        if !registers_match(pwm_cfg0, therm_ref) {
            return Err(FanRefusal::RegisterMismatch);
        }

        let bit = rom_bit::locate(rom, 0).map_err(|_| FanRefusal::BitOrTableHeader)?;
        if bit.status != NvStatus::OK {
            return Err(FanRefusal::BitOrTableHeader);
        }
        let perf = rom_bit::find_bit_token(rom, bit.offset, rom_bit::BitTokenId::Perf)
            .map_err(|_| FanRefusal::BitOrTableHeader)?
            .filter(|t| t.data_version == 2 && usize::from(t.data_size) >= BIT_P_FAN_POLICY_PTR + 4)
            .ok_or(FanRefusal::BitOrTableHeader)?;
        let perf_start = perf.data_ptr as usize;
        let perf_end = perf_start.saturating_add(usize::from(perf.data_size));
        let perf_bytes = rom
            .get(perf_start..perf_end)
            .ok_or(FanRefusal::BitOrTableHeader)?;

        let cooler_tbl = bit_perf_table(rom, perf_bytes, BIT_P_FAN_COOLER_PTR)?;
        let policy_tbl = bit_perf_table(rom, perf_bytes, BIT_P_FAN_POLICY_PTR)?;

        let cooler = Self::parse_cooler(rom, cooler_tbl, pwm_cfg0 & PWM_PERIOD_MASK, therm_ref)?;
        let policy = Self::parse_policy(policy_tbl)?;
        // Policy curve endpoints must stay within the bound cooler's hardware PWM and RPM bounds.
        if policy.pwm_low_pct < cooler.pwm_min_pct
            || policy.pwm_high_pct > cooler.pwm_max_pct
            || policy.rpm_low < cooler.rpm_min
            || policy.rpm_high > cooler.rpm_max
        {
            return Err(FanRefusal::PolicyEntry);
        }
        Ok(Self { cooler, policy })
    }

    fn parse_table_body(
        table: &[u8],
        expected_ver: u8,
        expected_hdr: usize,
        expected_entry: usize,
    ) -> Result<&[u8], FanRefusal> {
        let &[ver, hdr_size, entry_size, count, ..] = table else {
            return Err(FanRefusal::BitOrTableHeader);
        };
        if ver != expected_ver
            || usize::from(hdr_size) != expected_hdr
            || usize::from(entry_size) != expected_entry
            || count == 0
            || count > 32
        {
            return Err(FanRefusal::BitOrTableHeader);
        }
        let body_end = expected_hdr + usize::from(count) * expected_entry;
        table
            .get(expected_hdr..body_end)
            .ok_or(FanRefusal::BitOrTableHeader)
    }

    fn parse_cooler(
        rom: &[u8],
        table: &[u8],
        pwm_period: u32,
        therm_ref: u32,
    ) -> Result<CoolerEntry, FanRefusal> {
        let body = Self::parse_table_body(
            table,
            VBIOS_COOLER_VERSION,
            VBIOS_COOLER_HEADER_BYTES,
            VBIOS_COOLER_ENTRY_BYTES,
        )?;
        let rows = body.as_chunks::<VBIOS_COOLER_ENTRY_BYTES>().0;
        let row = &rows[0];
        if row[0] != COOLER_TYPE_ACTIVE_PWM_TACH_CORR
            || rows[1..].iter().any(|r| r[0] != COOLER_TYPE_NONE)
        {
            return Err(FanRefusal::CoolerEntry);
        }

        // Gate unexercised or ambiguous cooler fields to the traced card's values so boards
        // with unmapped flags, non-unity scaling, or non-100% maxFanPwm refuse cleanly.
        // Stock accepts these boards; we refuse them (stock divergence SD-5281).
        let flags0 = row[1];
        let pwm_min_pct = row[2];
        let pwm_max_pct = row[3];
        let tach_func = row[4];
        let tach_rate = row[5];
        let scaling = idx::u16(row, 6);
        let offset = idx::u16(row, 8);
        let pwm_func = row[0x0a];
        let pwm_freq = le24(&row[0x0b..0x0e]);
        let rpm_min = idx::u16(row, 0x0e);
        let rpm_max = idx::u16(row, 0x10);
        let prop_gain = idx::u16(row, 0x12);
        let max_fan_hold_ms = idx::u16(row, 0x14);
        let flags1 = row[0x16];
        let max_fan_pwm_pct = row[0x17];
        let trailing = idx::u16(row, 0x18);

        if flags0 != 0
            || pwm_min_pct > pwm_max_pct
            || pwm_max_pct > 100
            || tach_func == u8::MAX
            || tach_rate == 0
            || scaling != COOLER_SCALING_UNITY_SFXP4_12
            || offset != 0
            || pwm_func != DCB_GPIO_FUNC_FAN
            || pwm_freq == 0
            || SCI_FAN_CLOCK_HZ / pwm_freq != pwm_period
            || rpm_min > rpm_max
            || rpm_max == 0
            || flags1 != 0
            || max_fan_pwm_pct != 100
            // Stock `_nv027030rm` / `_nv027031rm` / `_nv013272rm` (also enforced by
            // `gv100_pmu_tables.rs`) require `max_fan_pwm_pct` in `1..=pwm_max_pct` when
            // `max_fan_hold_ms != 0`; refuse a MAXFAN duty above the cooler PWM ceiling.
            || (max_fan_hold_ms != 0 && max_fan_pwm_pct > pwm_max_pct)
            || trailing != 0
        {
            return Err(FanRefusal::CoolerEntry);
        }

        if tach_func == pwm_func {
            return Err(FanRefusal::DcbGpio);
        }
        let gpio_off = dcb_gpio_table_off(rom)?;
        let mut read = |off: usize| rom.get(off).copied();
        let tach_entry = find_dcb41_gpio_by_func_with(gpio_off, rom.len(), tach_func, &mut read)
            .ok_or(FanRefusal::DcbGpio)?;
        let pwm_entry = find_dcb41_gpio_by_func_with(gpio_off, rom.len(), pwm_func, &mut read)
            .ok_or(FanRefusal::DcbGpio)?;
        // Traced GP102 SCI_FAN routing: GPIO pin 16, standard output mode (`out_hw_enum == 0`),
        // with both off/on output enables set (`_nv059910rm` / mmiotrace L779229).
        if tach_entry.pin == pwm_entry.pin
            || pwm_entry.pin != 16
            || pwm_entry.out_hw_enum != 0
            || pwm_entry.off_enable != 1
            || pwm_entry.on_enable != 1
        {
            return Err(FanRefusal::DcbGpio);
        }
        let tach_pin = tach_entry.pin;
        let pwm_inverted = pwm_entry.active_low;

        Ok(CoolerEntry {
            cooler_type: row[0],
            pwm_min_pct,
            pwm_max_pct,
            tach_rate,
            tach_pin,
            pwm_inverted,
            pwm_period,
            therm_ref,
            rpm_min,
            rpm_max,
            prop_gain,
            max_fan_hold_ms,
        })
    }

    fn parse_policy(table: &[u8]) -> Result<PolicyEntry, FanRefusal> {
        let body = Self::parse_table_body(
            table,
            VBIOS_POLICY_VERSION,
            VBIOS_POLICY_HEADER_BYTES,
            VBIOS_POLICY_ENTRY_BYTES,
        )?;
        if table[4] != 0 {
            return Err(FanRefusal::BitOrTableHeader);
        }
        let rows = body.as_chunks::<VBIOS_POLICY_ENTRY_BYTES>().0;
        let row = &rows[0];
        if row[0] != POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM
            || rows[1..].iter().any(|r| r[0] != POLICY_TYPE_NONE)
        {
            return Err(FanRefusal::PolicyEntry);
        }

        let flags0 = row[1];
        let cooler_idx = row[2];
        let sampling_period_ms = idx::u16(row, 3);
        let iir_gain_min = idx::u16(row, 5);
        let iir_gain_max = idx::u16(row, 7);
        let iir_gain_short_term = idx::u16(row, 9);
        let iir_long_term_sampling_ratio = row[0x0b];
        let iir_filter_power = row[0x0c];
        let iir_filter_width_upper = idx::u16(row, 0x0d) as i16;
        let iir_filter_width_lower = idx::u16(row, 0x0f) as i16;
        let pwm_low_pct = row[0x11];
        let pwm_mid_pct = row[0x12];
        let pwm_high_pct = row[0x13];
        let curve_flags = row[0x14];
        let tj_low = idx::u16(row, 0x15) as i16;
        let rpm_low = idx::u16(row, 0x17);
        let tj_mid = idx::u16(row, 0x19) as i16;
        let rpm_mid = idx::u16(row, 0x1b);
        let tj_high = idx::u16(row, 0x1d) as i16;
        let rpm_high = idx::u16(row, 0x1f);
        let fan_stop_power_topology_idx = row[0x31];

        if flags0 != 1
            || cooler_idx != 0
            || sampling_period_ms == 0
            || pwm_low_pct > pwm_mid_pct
            || pwm_mid_pct > pwm_high_pct
            || pwm_high_pct > 100
            || curve_flags != 0
            || tj_low < 0
            || tj_low >= tj_mid
            || tj_mid >= tj_high
            || rpm_low > rpm_mid
            || rpm_mid > rpm_high
        {
            return Err(FanRefusal::PolicyEntry);
        }

        // Unexercised fan-stop fields (`+0x21..+0x30`, `+0x32..+0x34`) and power topology index:
        // refuse cleanly rather than guessing bit layouts for semi-passive boards.
        // Stock accepts these boards; we refuse them (stock divergence SD-5281).
        if row[0x21..0x31].iter().any(|&b| b != 0)
            || fan_stop_power_topology_idx != u8::MAX
            || row[0x32..0x35].iter().any(|&b| b != 0)
        {
            return Err(FanRefusal::FanStopUnsupported);
        }

        Ok(PolicyEntry {
            policy_type: row[0],
            cooler_idx,
            sampling_period_ms,
            iir_gain_min,
            iir_gain_max,
            iir_gain_short_term,
            iir_long_term_sampling_ratio,
            iir_filter_power,
            iir_filter_width_upper,
            iir_filter_width_lower,
            pwm_low_pct,
            pwm_mid_pct,
            pwm_high_pct,
            tj_low,
            rpm_low,
            tj_mid,
            rpm_mid,
            tj_high,
            rpm_high,
            fan_stop_power_topology_idx,
        })
    }

    fn init_group_payload(
        out: &mut [u8],
        expected_len: usize,
        class_id: u8,
    ) -> Result<(), NvStatus> {
        if out.len() != expected_len {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        idx::zero(out);
        write_boardobjgrp_e32_header(out, class_id, 1, 1);
        out[1] = 0xff;
        Ok(())
    }

    #[inline(never)]
    pub fn serialize_cooler(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        Self::init_group_payload(out, COOLER_GROUP_BYTES, CLASS_COOLER)?;

        let c = &self.cooler;
        let obj = &mut out[COOLER_HEADER_BYTES..COOLER_HEADER_BYTES + COOLER_OBJECT_BYTES];
        obj[0x00] = c.cooler_type;
        obj[0x06] = 1;
        obj[0x07] = c.tach_rate;
        obj[0x08] = c.tach_pin;
        idx::put_u32(obj, 0x0c, u32::from(c.rpm_min));
        idx::put_u32(obj, 0x10, u32::from(c.rpm_max));
        idx::put_u32(obj, 0x14, rom_percent_q16(c.pwm_min_pct));
        idx::put_u32(obj, 0x18, rom_percent_q16(c.pwm_max_pct));
        idx::put_u32(obj, 0x1c, c.pwm_period);
        idx::put_u32(
            obj,
            0x20,
            if c.max_fan_hold_ms == 0 {
                0
            } else {
                c.therm_ref
            },
        );
        idx::put_u32(obj, 0x24, 0x0001_0000);
        let hold_ticks = ((u64::from(c.max_fan_hold_ms) * 1_000_000) >> 10) as u32;
        idx::put_u32(obj, 0x28, hold_ticks);
        idx::put_u32(obj, 0x30, PWM_SOURCE_SCI_FAN);
        obj[0x34] = u8::from(c.pwm_inverted);
        idx::put_u32(obj, 0x38, u32::from(c.prop_gain));
        Ok(())
    }

    #[inline(never)]
    pub fn serialize_policy(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        Self::init_group_payload(out, POLICY_GROUP_BYTES, CLASS_POLICY)?;
        out[0x0c] = 1;

        let p = &self.policy;
        let curve = [
            FanPolicyCurvePoint {
                temperature_q5: p.tj_low as u16,
                pwm_percent: p.pwm_low_pct,
                rpm: p.rpm_low,
            },
            FanPolicyCurvePoint {
                temperature_q5: p.tj_mid as u16,
                pwm_percent: p.pwm_mid_pct,
                rpm: p.rpm_mid,
            },
            FanPolicyCurvePoint {
                temperature_q5: p.tj_high as u16,
                pwm_percent: p.pwm_high_pct,
                rpm: p.rpm_high,
            },
        ];

        let obj = &mut out[POLICY_HEADER_BYTES..POLICY_HEADER_BYTES + POLICY_OBJECT_BYTES];
        obj[0x00] = p.policy_type;
        obj[0x05] = 0xff;
        obj[0x06] = p.cooler_idx;
        idx::put_u16(obj, 0x08, p.sampling_period_ms);
        idx::put_u32(obj, 0x10, u32::from(p.iir_gain_min));
        idx::put_u32(obj, 0x14, u32::from(p.iir_gain_max));
        idx::put_u32(obj, 0x18, u32::from(p.iir_gain_short_term));
        obj[0x1c] = p.iir_long_term_sampling_ratio;
        obj[0x1d] = p.iir_filter_power;
        idx::put_u32(obj, 0x20, sfxp11_5_to_24_8(p.iir_filter_width_lower) as u32);
        idx::put_u32(obj, 0x24, sfxp11_5_to_24_8(p.iir_filter_width_upper) as u32);
        let curve_dst: &mut [u8; FAN_POLICY_CURVE_BYTES] = (&mut obj
            [FAN_POLICY_CURVE_OFFSET..FAN_POLICY_CURVE_OFFSET + FAN_POLICY_CURVE_BYTES])
            .try_into()
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        write_fan_policy_curve(curve_dst, curve).ok_or(NvStatus::INVALID_ARGUMENT)?;
        obj[0x60] = p.fan_stop_power_topology_idx;
        Ok(())
    }
}

pub fn build_load_rpc(load: bool) -> [u8; LOAD_RPC_BYTES] {
    let mut rpc = [0u8; LOAD_RPC_BYTES];
    rpc[1] = UNIT_FAN;
    rpc[2] = FUNC_LOAD;
    rpc[0x10] = u8::from(load);
    rpc
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// Non-zero prefix of class 0x16 (cooler) payload from mmiotrace L779229-L779256.
    const TRACED_COOLER_PREFIX: [u8; 0x4a] = [
        0x01, 0xff, 0x16, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x74, 0x0e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xe8,
        0x03, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x7c, 0x81, 0x4a, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x85, 0x0b,
    ];

    /// Non-zero prefix of class 0x17 (fan policy) payload from mmiotrace L780056-L780091.
    const TRACED_POLICY_PREFIX: [u8; 0x71] = [
        0x01, 0xff, 0x17, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x42, 0x00, 0x00, 0x00, 0xbe, 0xff, 0x00, 0x00, 0x23, 0x2b, 0x00, 0x00, 0x0a,
        0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x54, 0x00, 0x00,
        0xae, 0x47, 0x00, 0x00, 0x80, 0x0c, 0x00, 0x00, 0x00, 0x1c, 0x02, 0x00, 0x1e, 0x5e, 0x00,
        0x00, 0x00, 0x9d, 0x16, 0x00, 0x55, 0x53, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff,
    ];

    /// Exact Fan Cooler Table v1.0 bytes from `86.02.39.00.90` at `0x202d2`.
    const OUR_VBIOS_COOLER_TABLE: [u8; 30] = [
        0x10, 0x04, 0x1a, 0x01, 0x02, 0x00, 0x00, 0x64, 0x3d, 0x02, 0x00, 0x10, 0x00, 0x00, 0x09,
        0x78, 0x69, 0x00, 0x00, 0x00, 0x74, 0x0e, 0x85, 0x0b, 0x88, 0x13, 0x00, 0x64, 0x00, 0x00,
    ];

    /// Exact Fan Policy Table v1.0 bytes from `86.02.39.00.90` at `0x202f0`.
    const OUR_VBIOS_POLICY_TABLE: [u8; 58] = [
        0x10, 0x05, 0x35, 0x01, 0x00, 0x01, 0x01, 0x00, 0xc8, 0x00, 0x42, 0x00, 0xbe, 0xff, 0x23,
        0x2b, 0x0a, 0x01, 0x00, 0x02, 0x80, 0x00, 0x00, 0x1c, 0x51, 0x00, 0x40, 0x06, 0x00, 0x00,
        0x80, 0x0a, 0x80, 0x0c, 0x40, 0x0b, 0x74, 0x0e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00,
    ];

    /// Exact DCB GPIO v4.1 entries for tach (`0x3d` @ `0x4c99`) and fan PWM (`0x09` @ `0x4ca8`).
    const OUR_GPIO_ENTRIES: [[u8; 5]; 2] = [
        [0x0d, 0x3d, 0x00, 0x18, 0xef],
        [0x10, 0x09, 0x00, 0x80, 0xbf],
    ];

    fn build_synthetic_rom(
        cooler_table: &[u8],
        policy_table: &[u8],
        gpio_entries: &[[u8; 5]],
    ) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x800];
        // DCB header at 0x80, GPIO table at 0xc0.
        rom[0x36..0x38].copy_from_slice(&0x0080u16.to_le_bytes());
        rom[0x80] = 0x41;
        rom[0x81] = 0x23;
        rom[0x86..0x8a].copy_from_slice(&[0xcb, 0xbd, 0xdc, 0x4e]);
        rom[0x8a..0x8c].copy_from_slice(&0x00c0u16.to_le_bytes());

        rom[0xc0] = 0x41;
        rom[0xc1] = 0x06;
        rom[0xc2] = gpio_entries.len() as u8;
        rom[0xc3] = 5;
        for (i, row) in gpio_entries.iter().enumerate() {
            let off = 0xc6 + i * 5;
            rom[off..off + 5].copy_from_slice(row);
        }

        // BIT header at 0x100 with 1 token ('P' v2 at 0x140, size 0x60).
        let bit = 0x100;
        rom[bit..bit + 6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 1;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);

        let tok = bit + 12;
        rom[tok] = b'P';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x0060u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x0140u16.to_le_bytes());

        let cooler_off = 0x200u32;
        let policy_off = 0x300u32;
        rom[0x140 + BIT_P_FAN_COOLER_PTR..0x140 + BIT_P_FAN_COOLER_PTR + 4]
            .copy_from_slice(&cooler_off.to_le_bytes());
        rom[0x140 + BIT_P_FAN_POLICY_PTR..0x140 + BIT_P_FAN_POLICY_PTR + 4]
            .copy_from_slice(&policy_off.to_le_bytes());

        rom[cooler_off as usize..cooler_off as usize + cooler_table.len()]
            .copy_from_slice(cooler_table);
        rom[policy_off as usize..policy_off as usize + policy_table.len()]
            .copy_from_slice(policy_table);
        rom
    }

    fn assert_matches_traced(tables: &FanTables) {
        let mut cooler = std::vec![0xaa; COOLER_GROUP_BYTES];
        tables.serialize_cooler(&mut cooler).unwrap();
        assert_eq!(&cooler[..TRACED_COOLER_PREFIX.len()], &TRACED_COOLER_PREFIX);
        assert!(cooler[TRACED_COOLER_PREFIX.len()..].iter().all(|&b| b == 0));

        let mut policy = std::vec![0xaa; POLICY_GROUP_BYTES];
        tables.serialize_policy(&mut policy).unwrap();
        assert_eq!(&policy[..TRACED_POLICY_PREFIX.len()], &TRACED_POLICY_PREFIX);
        assert!(policy[TRACED_POLICY_PREFIX.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn vbios_fixture_matches_traced_payloads_byte_for_byte() {
        let rom = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &OUR_GPIO_ENTRIES,
        );
        let tables = FanTables::from_rom(
            &rom,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF,
        )
        .unwrap();
        assert_matches_traced(&tables);
    }

    #[test]
    #[ignore = "requires a captured GP102 PROM dump"]
    fn gp102_prom_matches_traced_fan_payloads() {
        let prom = std::fs::read(std::env::var_os("GP102_PROM_ROM").unwrap()).unwrap();
        let mut rom = std::vec![0u8; prom.len()];
        let len = super::super::gp107_voltage::assemble_prom_image(&prom, &mut rom).unwrap();
        let tables = FanTables::from_rom(
            &rom[..len],
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF,
        )
        .unwrap();
        assert_matches_traced(&tables);
    }

    #[test]
    fn other_board_vbios_values_build_expected_payloads() {
        let mut cooler_tbl = std::vec::Vec::from(OUR_VBIOS_COOLER_TABLE);
        // Add a disabled slot 1 (`type = 0`) to confirm multi-entry tables with disabled tails pass.
        cooler_tbl[3] = 2;
        cooler_tbl.extend_from_slice(&[0u8; VBIOS_COOLER_ENTRY_BYTES]);
        // Custom board: 20% min, 100% max (required when hold > 0 and max_fan_pwm == 100), tach_rate=4, rpm_min=800, rpm_max=3000, prop_gain=0x0800, hold=3000ms.
        cooler_tbl[4 + 2] = 20;
        cooler_tbl[4 + 3] = 100;
        cooler_tbl[4 + 5] = 4;
        cooler_tbl[4 + 0x0e..4 + 0x10].copy_from_slice(&800u16.to_le_bytes());
        cooler_tbl[4 + 0x10..4 + 0x12].copy_from_slice(&3000u16.to_le_bytes());
        cooler_tbl[4 + 0x12..4 + 0x14].copy_from_slice(&0x0800u16.to_le_bytes());
        cooler_tbl[4 + 0x14..4 + 0x16].copy_from_slice(&3000u16.to_le_bytes());

        let mut policy_tbl = std::vec::Vec::from(OUR_VBIOS_POLICY_TABLE);
        // Custom curve: pwm [20%, 50%, 95%], tj [40C, 70C, 85C], rpm [800, 2000, 3000].
        policy_tbl[5 + 0x11] = 20;
        policy_tbl[5 + 0x12] = 50;
        policy_tbl[5 + 0x13] = 95;
        policy_tbl[5 + 0x15..5 + 0x17].copy_from_slice(&(40i16 * 32).to_le_bytes());
        policy_tbl[5 + 0x17..5 + 0x19].copy_from_slice(&800u16.to_le_bytes());
        policy_tbl[5 + 0x19..5 + 0x1b].copy_from_slice(&(70i16 * 32).to_le_bytes());
        policy_tbl[5 + 0x1b..5 + 0x1d].copy_from_slice(&2000u16.to_le_bytes());
        policy_tbl[5 + 0x1d..5 + 0x1f].copy_from_slice(&(85i16 * 32).to_le_bytes());
        policy_tbl[5 + 0x1f..5 + 0x21].copy_from_slice(&3000u16.to_le_bytes());

        // Different tach pin (pin 12) and non-inverted fan PWM (`on_data = 1`, bit 6 set -> active_low = false).
        let gpio = [
            [0x0c, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x09, 0x00, 0x80, 0xff],
        ];
        let rom = build_synthetic_rom(&cooler_tbl, &policy_tbl, &gpio);
        let tables = FanTables::from_rom(
            &rom,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF,
        )
        .unwrap();

        let mut cooler = std::vec![0u8; COOLER_GROUP_BYTES];
        tables.serialize_cooler(&mut cooler).unwrap();
        assert_eq!(cooler[0x17], 4);
        assert_eq!(cooler[0x18], 12);
        assert_eq!(idx::u32(&cooler, 0x1c), 800);
        assert_eq!(idx::u32(&cooler, 0x20), 3000);
        assert_eq!(idx::u32(&cooler, 0x24), rom_percent_q16(20));
        assert_eq!(idx::u32(&cooler, 0x28), rom_percent_q16(100));
        assert_eq!(idx::u32(&cooler, 0x30), EXPECTED_THERM_REF);
        assert_eq!(
            idx::u32(&cooler, 0x38),
            ((3000u64 * 1_000_000) >> 10) as u32
        );
        assert_eq!(cooler[0x44], 0);
        assert_eq!(idx::u32(&cooler, 0x48), 0x0800);

        let mut policy = std::vec![0u8; POLICY_GROUP_BYTES];
        tables.serialize_policy(&mut policy).unwrap();
        assert_eq!(idx::u32(&policy, 0x38), (70u32) << 8);
        assert_eq!(idx::u32(&policy, 0x3c), 0x8000);
        assert_eq!(idx::u32(&policy, 0x40), 2000);
        // (2000 - 800) / (70 - 40) = 40 RPM/C -> 40 * 256 = 0x2800
        assert_eq!(idx::u32(&policy, 0x48), 40 << 8);
        // (3000 - 2000) / (85 - 70) = 66.6667 RPM/C -> round(66.6667 * 256) = 17067 = 0x42ab
        assert_eq!(idx::u32(&policy, 0x50), 0x42ab);
    }

    #[test]
    fn structural_gates_refuse_unexpected_boards() {
        let base_rom = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &OUR_GPIO_ENTRIES,
        );

        assert_eq!(
            FanTables::from_rom(
                &base_rom,
                0x1b00_10de,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::UnsupportedDevice)
        );
        assert_eq!(
            FanTables::from_rom(
                &base_rom,
                PCI_ID_GTX_1080_TI,
                0x1900_03ea,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::RegisterMismatch)
        );
        assert_eq!(
            FanTables::from_rom(&base_rom, PCI_ID_GTX_1080_TI, EXPECTED_PWM_CONFIG, 0),
            Err(FanRefusal::RegisterMismatch)
        );
        assert_eq!(
            FanTables::from_rom(
                &base_rom,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                0xbadf_1100
            ),
            Err(FanRefusal::RegisterMismatch)
        );
        assert_eq!(
            FanTables::from_rom(
                &[],
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::BitOrTableHeader)
        );

        // Non-zero fan-stop temperature triggers clean FanStopUnsupported refusal.
        let mut stop_policy = OUR_VBIOS_POLICY_TABLE;
        stop_policy[5 + 0x21..5 + 0x23].copy_from_slice(&(50i16 * 32).to_le_bytes());
        let rom_stop =
            build_synthetic_rom(&OUR_VBIOS_COOLER_TABLE, &stop_policy, &OUR_GPIO_ENTRIES);
        assert_eq!(
            FanTables::from_rom(
                &rom_stop,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::FanStopUnsupported)
        );

        // Non-unity cooler scaling refuses cleanly instead of guessing obj+0x24 source.
        let mut bad_scale = OUR_VBIOS_COOLER_TABLE;
        bad_scale[4 + 6..4 + 8].copy_from_slice(&0x1200u16.to_le_bytes());
        let rom_scale = build_synthetic_rom(&bad_scale, &OUR_VBIOS_POLICY_TABLE, &OUR_GPIO_ENTRIES);
        assert_eq!(
            FanTables::from_rom(
                &rom_scale,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::CoolerEntry)
        );

        // Unverified thermal reference value (e.g. 0x01 != EXPECTED_THERM_REF 0x60) refuses cleanly.
        assert_eq!(
            FanTables::from_rom(&base_rom, PCI_ID_GTX_1080_TI, EXPECTED_PWM_CONFIG, 0x01),
            Err(FanRefusal::RegisterMismatch)
        );

        // Unsupported policy table version refuses cleanly.
        let mut bad_ver = OUR_VBIOS_POLICY_TABLE;
        bad_ver[0] = 0x20;
        let rom_ver = build_synthetic_rom(&OUR_VBIOS_COOLER_TABLE, &bad_ver, &OUR_GPIO_ENTRIES);
        assert_eq!(
            FanTables::from_rom(
                &rom_ver,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::BitOrTableHeader)
        );

        // Malformed DCB signature refuses cleanly with DcbGpio.
        let mut bad_dcb = base_rom.clone();
        bad_dcb[0x86] ^= 0xff;
        assert_eq!(
            FanTables::from_rom(
                &bad_dcb,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Malformed GPIO table version refuses cleanly with DcbGpio.
        let mut bad_gpio_hdr = base_rom.clone();
        bad_gpio_hdr[0xc0] = 0x40;
        assert_eq!(
            FanTables::from_rom(
                &bad_gpio_hdr,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Missing fan PWM GPIO function refuses cleanly with DcbGpio.
        let no_fan_gpio = [[0x0d, 0x3d, 0x00, 0x00, 0x00]];
        let rom_no_pwm = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &no_fan_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_no_pwm,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Missing tach GPIO function refuses cleanly with DcbGpio.
        let no_tach_gpio = [[0x10, 0x09, 0x00, 0x00, 0x00]];
        let rom_no_tach = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &no_tach_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_no_tach,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Truncated policy table body at end of ROM refuses cleanly with BitOrTableHeader.
        let mut rom_trunc = base_rom.clone();
        let policy_off = idx::u32(&base_rom, 0x140 + BIT_P_FAN_POLICY_PTR) as usize;
        rom_trunc.truncate(policy_off + 10);
        assert_eq!(
            FanTables::from_rom(
                &rom_trunc,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::BitOrTableHeader)
        );

        // Non-increasing temperature breakpoints (tj_mid <= tj_low) refuse cleanly with PolicyEntry
        // instead of dividing by zero during slope serialization.
        let mut bad_curve = OUR_VBIOS_POLICY_TABLE;
        let tj_low = [bad_curve[5 + 0x15], bad_curve[5 + 0x16]];
        bad_curve[5 + 0x19..5 + 0x1b].copy_from_slice(&tj_low);
        let rom_bad_curve =
            build_synthetic_rom(&OUR_VBIOS_COOLER_TABLE, &bad_curve, &OUR_GPIO_ENTRIES);
        assert_eq!(
            FanTables::from_rom(
                &rom_bad_curve,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::PolicyEntry)
        );
    }

    #[test]
    fn gpio_alias_and_duplicate_function_lookup() {
        // Tachometer function aliasing PWM function (0x09) refuses cleanly with DcbGpio.
        let mut alias_cooler = OUR_VBIOS_COOLER_TABLE;
        alias_cooler[4 + 4] = DCB_GPIO_FUNC_FAN;
        let only_pwm_gpio = [[0x10, 0x09, 0x00, 0x80, 0xbf]];
        let rom_alias_func =
            build_synthetic_rom(&alias_cooler, &OUR_VBIOS_POLICY_TABLE, &only_pwm_gpio);
        assert_eq!(
            FanTables::from_rom(
                &rom_alias_func,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Distinct tach/PWM functions sharing the same physical GPIO pin refuse cleanly.
        let same_pin_gpio = [
            [0x10, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x09, 0x00, 0x80, 0xbf],
        ];
        let rom_same_pin = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &same_pin_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_same_pin,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // PWM function aliased by raw byte 0x7b (maps to the same logical ID as 0x09) resolves to pin 16.
        let alias_pwm_gpio = [
            [0x0d, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x7b, 0x00, 0x80, 0xbf],
        ];
        let rom_alias_pwm = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &alias_pwm_gpio,
        );
        assert!(FanTables::from_rom(
            &rom_alias_pwm,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF
        )
        .is_ok());

        // Duplicate GPIO entries advertising the same function resolve to the lowest registered pin
        // (pin 16 here), as the shared DCB 4.1 lookup does.
        let dup_pwm_gpio = [
            [0x0d, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x09, 0x00, 0x80, 0xbf],
            [0x11, 0x09, 0x00, 0x80, 0xaf],
        ];
        let rom_dup_gpio = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &dup_pwm_gpio,
        );
        assert!(FanTables::from_rom(
            &rom_dup_gpio,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF
        )
        .is_ok());
    }

    #[test]
    fn load_rpc_encodes_load_and_unload() {
        let expected_load: [u8; 20] = [
            0x00, 0x12, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        ];
        let expected_unload: [u8; 20] = [
            0x00, 0x12, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(build_load_rpc(true), expected_load);
        assert_eq!(build_load_rpc(false), expected_unload);
    }

    #[test]
    fn gpio_skip_header_routing_and_zero_hold_rules() {
        let base_rom = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &OUR_GPIO_ENTRIES,
        );

        // GPIO v4.1 header length < 6 (e.g. 5) must be refused (matches dcb_gpio.rs).
        let mut short_gpio_hdr = base_rom.clone();
        short_gpio_hdr[0xc1] = 5;
        assert_eq!(
            FanTables::from_rom(
                &short_gpio_hdr,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // DCB 4.x header declaring length 12 (below the 23-byte layout minimum) refuses cleanly with DcbGpio.
        let mut short_dcb_hdr = base_rom.clone();
        short_dcb_hdr[0x81] = 12;
        assert_eq!(
            FanTables::from_rom(
                &short_dcb_hdr,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Skipped GPIO entry (bit 6 set on byte 0: 0x0d | 0x40 = 0x4d) must be ignored.
        let skipped_tach_gpio = [
            [0x4d, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x09, 0x00, 0x80, 0xbf],
        ];
        let rom_skipped = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &skipped_tach_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_skipped,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // PWM GPIO entry on an unexpected pin (pin 15) or non-zero out_hw_enum (0x5c) must be refused.
        let wrong_pin_gpio = [
            [0x0d, 0x3d, 0x00, 0x18, 0xef],
            [0x0f, 0x09, 0x00, 0x80, 0xbf],
        ];
        let rom_wrong_pin = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &wrong_pin_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_wrong_pin,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        let wrong_sel_gpio = [
            [0x0d, 0x3d, 0x00, 0x18, 0xef],
            [0x10, 0x09, 0x5c, 0x80, 0xbf],
        ];
        let rom_wrong_sel = build_synthetic_rom(
            &OUR_VBIOS_COOLER_TABLE,
            &OUR_VBIOS_POLICY_TABLE,
            &wrong_sel_gpio,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_wrong_sel,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Zero max_fan_hold_ms clears the MAXFAN event mask (obj+0x20 == 0, matching fan_cooler.rs).
        let mut zero_hold_cooler = OUR_VBIOS_COOLER_TABLE;
        zero_hold_cooler[4 + 0x14..4 + 0x16].copy_from_slice(&0u16.to_le_bytes());
        let rom_zero_hold = build_synthetic_rom(
            &zero_hold_cooler,
            &OUR_VBIOS_POLICY_TABLE,
            &OUR_GPIO_ENTRIES,
        );
        let tables = FanTables::from_rom(
            &rom_zero_hold,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF,
        )
        .unwrap();
        let mut cooler = std::vec![0u8; COOLER_GROUP_BYTES];
        tables.serialize_cooler(&mut cooler).unwrap();
        assert_eq!(idx::u32(&cooler, COOLER_HEADER_BYTES + 0x20), 0);
        assert_eq!(idx::u32(&cooler, COOLER_HEADER_BYTES + 0x28), 0);

        // Nonzero max_fan_hold_ms with max_fan_pwm_pct (100%) > pwm_max_pct (95%) refuses cleanly.
        let mut cap_below_maxfan = OUR_VBIOS_COOLER_TABLE;
        cap_below_maxfan[4 + 3] = 95;
        let mut policy_cap95 = OUR_VBIOS_POLICY_TABLE;
        policy_cap95[5 + 0x13] = 95;
        let rom_cap_hold = build_synthetic_rom(&cap_below_maxfan, &policy_cap95, &OUR_GPIO_ENTRIES);
        assert_eq!(
            FanTables::from_rom(
                &rom_cap_hold,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF,
            ),
            Err(FanRefusal::CoolerEntry)
        );
        // Same 95% PWM cap with max_fan_hold_ms == 0 is accepted (MAXFAN disabled).
        cap_below_maxfan[4 + 0x14..4 + 0x16].copy_from_slice(&0u16.to_le_bytes());
        let rom_cap_no_hold =
            build_synthetic_rom(&cap_below_maxfan, &policy_cap95, &OUR_GPIO_ENTRIES);
        let tables_cap95 = FanTables::from_rom(
            &rom_cap_no_hold,
            PCI_ID_GTX_1080_TI,
            EXPECTED_PWM_CONFIG,
            EXPECTED_THERM_REF,
        )
        .unwrap();
        let mut cooler_cap95 = std::vec![0u8; COOLER_GROUP_BYTES];
        tables_cap95.serialize_cooler(&mut cooler_cap95).unwrap();
        assert_eq!(
            idx::u32(&cooler_cap95, COOLER_HEADER_BYTES + 0x18),
            rom_percent_q16(95)
        );
        assert_eq!(idx::u32(&cooler_cap95, COOLER_HEADER_BYTES + 0x20), 0);

        // Policy endpoint exceeding cooler RPM maximum (cooler max 3000 < policy high 3700) refuses cleanly.
        let mut lower_rpm_cooler = OUR_VBIOS_COOLER_TABLE;
        lower_rpm_cooler[4 + 0x10..4 + 0x12].copy_from_slice(&3000u16.to_le_bytes());
        let rom_rpm_mismatch = build_synthetic_rom(
            &lower_rpm_cooler,
            &OUR_VBIOS_POLICY_TABLE,
            &OUR_GPIO_ENTRIES,
        );
        assert_eq!(
            FanTables::from_rom(
                &rom_rpm_mismatch,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::PolicyEntry)
        );

        // DCB header whose declared length extends past EOF refuses cleanly with DcbGpio.
        let mut trunc_dcb_rom = base_rom.clone();
        let eof_dcb_off = trunc_dcb_rom.len() - 12;
        trunc_dcb_rom[0x36..0x38].copy_from_slice(&(eof_dcb_off as u16).to_le_bytes());
        let dcb_prefix = [
            0x41, 0x23, 0x00, 0x00, 0x00, 0x00, 0xcb, 0xbd, 0xdc, 0x4e, 0xc0, 0x00,
        ];
        trunc_dcb_rom[eof_dcb_off..eof_dcb_off + 12].copy_from_slice(&dcb_prefix);
        assert_eq!(
            FanTables::from_rom(
                &trunc_dcb_rom,
                PCI_ID_GTX_1080_TI,
                EXPECTED_PWM_CONFIG,
                EXPECTED_THERM_REF
            ),
            Err(FanRefusal::DcbGpio)
        );

        // Undersized/oversized serializer buffers return INVALID_ARGUMENT without mutating bytes.
        let mut short_buf = [0xa5u8; 8];
        assert_eq!(
            tables.serialize_cooler(&mut short_buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(short_buf, [0xa5u8; 8]);
        assert_eq!(
            tables.serialize_policy(&mut short_buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(short_buf, [0xa5u8; 8]);
    }
}
