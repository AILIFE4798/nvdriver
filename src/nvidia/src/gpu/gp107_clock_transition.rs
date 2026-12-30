//! Request layout for the GP107 single-rail FLL transition.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::{self, LUT_POINTS},
    gp107_clock_points::{evaluated_point, VfPair},
    gp107_clock_programs::ClockPrograms,
    gp107_clock_pstate::{ClockBounds, ClockPstates},
    gp107_clock_vfe::ClockVfe,
    gp107_voltage, gp10x_boost3_governor, rom_bit,
};
use nv_rs_abi::NvStatus;

pub const REQUEST_BYTES: usize = 0xd8;

pub const GPC2CLK: u32 = 0x1000;
pub const XBAR2CLK: u32 = 0x4000;
pub const SYS2CLK: u32 = 0x8000;
const GPC_DOMAIN: u8 = 0;
const XBAR_DOMAIN: u8 = 1;
const MEMORY_DOMAIN: u8 = 2;
const SYS_DOMAIN: u8 = 3;
const VIDEO_DOMAIN: u8 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogicRail {
    pub target_uv: u32,
    pub minimum_uv: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FllClocks {
    pub gpc_khz: u32,
    pub xbar_khz: u32,
    pub sys_khz: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperatingPoint {
    pub clocks: FllClocks,
    pub rail: LogicRail,
}

#[derive(Clone, Copy)]
pub enum VoltageAction {
    Validate,
    Set,
}

fn write_u32(out: &mut [u8], offset: usize, value: u32) {
    for (destination, byte) in out[offset..offset + 4].iter_mut().zip(value.to_le_bytes()) {
        *destination = core::hint::black_box(byte);
    }
}

fn initialize(out: &mut [u8; REQUEST_BYTES], unit: u8, function: u8) {
    let zero = core::hint::black_box(0);
    for byte in &mut out[..] {
        *byte = core::hint::black_box(zero);
    }
    out[1] = unit;
    out[2] = function;
}

impl LogicRail {
    /// The memory and video floor belongs to the destination state. The
    /// verified idle PWM can be lower while the idle clocks are still in use.
    /// The caller must settle the new rail before requesting higher clocks.
    pub fn can_raise_from(self, idle_uv: u32) -> bool {
        idle_uv != 0 && idle_uv < self.target_uv && self.validate().is_ok()
    }

    fn validate(self) -> Result<(), NvStatus> {
        if self.minimum_uv == 0 || self.target_uv < self.minimum_uv {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn write_record(self, out: &mut [u8], start: usize) {
        // The board has one logic rail at index zero.
        write_u32(out, start + 4, self.target_uv);
        write_u32(out, start + 8, self.minimum_uv);
    }

    /// The validation and apply RPCs use the same single-rail policy list.
    pub fn voltage_request(
        self,
        action: VoltageAction,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.validate()?;
        let function = match action {
            VoltageAction::Validate => 5,
            VoltageAction::Set => 2,
        };
        initialize(out, 0x0e, function);
        out[0x10] = 1; // Single-rail voltage policy client.
        out[0x14] = 1; // Active rail count.
        self.write_record(out, 0x18);
        for index in 1..8 {
            out[0x18 + index * 0x18] = u8::MAX;
        }
        Ok(())
    }
}

impl FllClocks {
    /// The three FLLs are programmed in opposite orders on up and down passes.
    pub fn clock_request(
        self,
        rail: LogicRail,
        ascending: bool,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        rail.validate()?;
        if self.gpc_khz == 0 || self.xbar_khz == 0 || self.sys_khz == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        initialize(out, 0x0d, 0x0b);
        out[0x10] = 3;
        let (gpc, sys) = if ascending { (0, 2) } else { (2, 0) };
        for (slot, domain, khz) in [
            (gpc, GPC2CLK, self.gpc_khz),
            (1, XBAR2CLK, self.xbar_khz),
            (sys, SYS2CLK, self.sys_khz),
        ] {
            let start = 0x14 + slot * 12;
            write_u32(out, start, domain);
            write_u32(out, start + 4, khz);
        }
        out[0xa4] = 1;
        rail.write_record(out, 0xa8);
        Ok(())
    }
}

fn point_at_or_above(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    requested_mhz: u16,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz >= requested_mhz
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    (point.frequency_mhz, point.voltage_uv) < (old.frequency_mhz, old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

fn slave_frequency(
    fll: &[u8],
    mask: u32,
    master_mhz: u16,
    ratio: u8,
    bounds: ClockBounds,
) -> Result<u32, NvStatus> {
    let ratio_mhz = u32::from(master_mhz) * u32::from(ratio) / 100;
    let target = ratio_mhz.clamp(u32::from(bounds.min_mhz), u32::from(bounds.max_mhz));
    let frequency = gp107_clock_fll::frequency_scale(fll, mask, None)?.round_down(target as u16);
    if frequency == 0
        || !(u32::from(bounds.min_mhz)..=u32::from(bounds.max_mhz)).contains(&frequency)
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(frequency * 1000)
}

/// Derive GP107's active FLL target using the board's boost request and
/// the actual signed-firmware results. This does not program a clock.
pub fn boost_operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
) -> Result<OperatingPoint, NvStatus> {
    operating_point(rom, fll, status, None)
}

#[inline(never)]
fn operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    request: Option<u16>,
) -> Result<OperatingPoint, NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let boost = pstates.boost_clock(0).ok_or(NvStatus::NOT_SUPPORTED)?;
    let active = pstates
        .state_by_id(boost.pstate_id)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let domains = ClockDomains::from_rom(rom)?;
    let programs = ClockPrograms::from_rom(rom)?;
    let gpc = active.clocks[usize::from(GPC_DOMAIN)];
    let requested_mhz =
        request.unwrap_or(u16::try_from(boost.frequency_mhz).map_err(|_| NvStatus::NOT_SUPPORTED)?);
    if !(gpc.min_mhz..=gpc.max_mhz).contains(&requested_mhz) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let gpc_point = point_at_or_above(&domains, &programs, status, GPC_DOMAIN, requested_mhz)?;
    if gpc_point.1.frequency_mhz > gpc.max_mhz {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // Both GPC readbacks must match the evaluated frequency exactly.
    // Rounding the request would select a different voltage/frequency point.
    for (domain, controller) in gp107_clock_fll::FLL_READBACK {
        if domain == GPC2CLK {
            let scale = gp107_clock_fll::frequency_scale(fll, domain, Some(controller))?;
            let mhz = gpc_point.1.frequency_mhz;
            if scale.round_down(mhz) != u32::from(mhz) {
                return Err(NvStatus::NOT_SUPPORTED);
            }
        }
    }
    // The logic-rail floor also covers the independent video and memory
    // clock programs in NVIDIA's GP107 active descriptor.
    let memory = active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz;
    let video = active.clocks[usize::from(VIDEO_DOMAIN)].max_mhz;
    let memory_point = point_at_or_above(&domains, &programs, status, MEMORY_DOMAIN, memory)?;
    let video_point = point_at_or_above(&domains, &programs, status, VIDEO_DOMAIN, video)?;
    let slave = |domain, mask| {
        let master_index = domains
            .domains()
            .find(|entry| entry.index == domain)
            .and_then(|entry| entry.master_index)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        let (master, point) = match master_index {
            GPC_DOMAIN => gpc_point,
            MEMORY_DOMAIN => memory_point,
            VIDEO_DOMAIN => video_point,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        let ratio = programs
            .slave_ratio(master, domain)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        slave_frequency(
            fll,
            mask,
            point.frequency_mhz,
            ratio,
            active.clocks[usize::from(domain)],
        )
    };
    let clocks = FllClocks {
        gpc_khz: u32::from(gpc_point.1.frequency_mhz) * 1000,
        xbar_khz: slave(XBAR_DOMAIN, XBAR2CLK)?,
        sys_khz: slave(SYS_DOMAIN, SYS2CLK)?,
    };
    let minimum_uv = memory_point.1.voltage_uv.max(video_point.1.voltage_uv);
    let rail = LogicRail {
        target_uv: gpc_point.1.voltage_uv.max(minimum_uv),
        minimum_uv,
    };
    Ok(OperatingPoint { clocks, rail })
}

/// Use temperature feedback alone on boards explicitly lacking a PMGR
/// TGP policy and a software target. A board with a power budget needs
/// a measured power loop. Missing or unfamiliar tables are not opt-outs.
fn mobile_voltage_ceiling(rom: &[u8]) -> Option<u32> {
    let bit = rom_bit::locate(rom, 0).ok()?;
    let perf = gp107_voltage::token_v2(rom, bit.offset, rom_bit::BitTokenId::Perf).ok()?;
    let power = crate::le::get::u32(perf, 0x2c)? as usize;
    let power = rom.get(power..).filter(|_| power != 0)?;
    let &[0x30, header, stride, count, ..] = power else {
        return None;
    };
    if header <= 10 || stride < 14 || !(1..=32).contains(&count) || *power.get(10)? != u8::MAX {
        return None;
    }
    power.get(..usize::from(header) + usize::from(stride) * usize::from(count))?;
    let (header, rows, _) = gp107_voltage::table_v10(rom, perf, 0x50, 6, 28).ok()?;
    // Thermal policy 1, GPU channel zero, UFXP11.5 limit.
    if header[4] != u8::MAX
        || !crate::le::idx::eq(&rows[..2], &[1, 0])
        || u32::from(crate::le::get::u16(rows, 2)? >> 5)
            < gp10x_boost3_governor::MIN_THERMAL_TARGET_C
    {
        return None;
    }
    let (_, rail, _) = gp107_voltage::table_v10(rom, perf, 0x68, 5, 11).ok()?;
    ClockVfe::from_rom(rom).ok()?.reliability_floor_uv(rail[4])
}

/// Select three progressively higher P0 requests from the same signed PMU
/// curve as the rated CUDA point. Stop at the first unverifiable transition.
/// The P2000 Mobile trace reaches the P0 ceiling under sustained GR load.
/// The spacing and sampling cadence are a driver policy (SD-332).
#[inline(never)]
pub fn dynamic_points(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    rated: OperatingPoint,
    mut accept: impl FnMut(OperatingPoint) -> bool,
) {
    let Some(ceiling) = mobile_voltage_ceiling(rom) else {
        return;
    };
    let Ok(states) = ClockPstates::from_rom(rom) else {
        return;
    };
    let Some(p0) = states.state_by_id(0) else {
        return;
    };
    if states
        .boost_clock(0)
        .is_none_or(|clock| clock.pstate_id != 0)
    {
        return;
    }
    let Ok(scale) = gp107_clock_fll::frequency_scale(fll, GPC2CLK, None) else {
        return;
    };
    let start = rated.clocks.gpc_khz / 1000;
    let end = u32::from(p0.clocks[usize::from(GPC_DOMAIN)].max_mhz);
    if end <= start {
        return;
    }
    let mut previous = rated;
    for step in 1..=3 {
        let request = start + ((end - start) * step).div_ceil(3);
        let Ok(point) = operating_point(rom, fll, status, Some(request as u16)) else {
            break;
        };
        if point.clocks.gpc_khz == previous.clocks.gpc_khz {
            continue;
        }
        if point.clocks.gpc_khz < previous.clocks.gpc_khz
            || point.clocks.xbar_khz < previous.clocks.xbar_khz
            || point.clocks.sys_khz < previous.clocks.sys_khz
            || point.rail.target_uv < previous.rail.target_uv
            || point.rail.target_uv > ceiling
            || point.rail.minimum_uv != rated.rail.minimum_uv
            || scale.round_down((point.clocks.gpc_khz / 1000) as u16) * 1000 != point.clocks.gpc_khz
            || !accept(point)
        {
            break;
        }
        previous = point;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn active_floor_applies_to_destination_only() {
        let active = LogicRail {
            target_uv: 743_750,
            minimum_uv: 706_250,
        };
        for idle in [700_000, 706_250, 712_500] {
            assert!(active.can_raise_from(idle));
        }
        for idle in [0, 743_750, 750_000] {
            assert!(!active.can_raise_from(idle));
        }
        let below_floor = LogicRail {
            target_uv: 700_000,
            ..active
        };
        assert!(!below_floor.can_raise_from(668_750));
        let mut packet = [0; REQUEST_BYTES];
        assert_eq!(
            below_floor.voltage_request(VoltageAction::Set, &mut packet),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    #[ignore = "requires the P2000 Mobile ROM, NVIDIA FLL group and evaluated curve"]
    fn gp107_dynamic_points_respect_p0_and_rail_limits() {
        let file = |name| std::fs::read(std::env::var_os(name).unwrap()).unwrap();
        let mut rom = file("GP107_BOARD_ROM");
        let status = file("GP107_STOCK_VF_STATUS");
        let groups =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let fll = std::fs::read(groups.join("group_0d_04_07ebc0.bin")).unwrap();
        let rated = boost_operating_point(&rom, &fll, &status).unwrap();
        // Both GPC controllers must be able to read back the rated point.
        for id in [3, 4] {
            let mut off_grid = fll.clone();
            let row = off_grid[0x30..]
                .as_chunks_mut::<0x40>()
                .0
                .iter_mut()
                .find(|row| row[4] == id)
                .unwrap();
            row[5] = 1;
            row[0xa..0xc].copy_from_slice(&1000u16.to_le_bytes());
            row[0xc..0xe].copy_from_slice(&1u16.to_le_bytes());
            assert_eq!(
                boost_operating_point(&rom, &off_grid, &status),
                Err(NvStatus::NOT_SUPPORTED),
                "controller {id}"
            );
        }
        assert_eq!(mobile_voltage_ceiling(&rom), Some(973_750));
        let mut points = std::vec::Vec::new();
        dynamic_points(&rom, &fll, &status, rated, |point| {
            points.push((point.clocks.gpc_khz, point.rail.target_uv));
            true
        });
        assert_eq!(
            points,
            [
                (2_708_000, 793_750),
                (2_885_000, 831_250),
                (3_088_000, 881_250)
            ]
        );
        let bit = rom_bit::locate(&rom, 0).unwrap();
        let perf = gp107_voltage::token_v2(&rom, bit.offset, rom_bit::BitTokenId::Perf).unwrap();
        let policy = crate::le::get::u32(perf, 0x2c).unwrap() as usize;
        let thermal = crate::le::get::u32(perf, 0x50).unwrap() as usize;
        let cvb = crate::le::get::u32(perf, 0x20).unwrap() as usize;
        let equation = cvb + 7 + usize::from(rom[cvb + 3]) * 25;
        // A lower reliability ceiling must exclude higher evaluated rows.
        let old = rom[equation + 3..equation + 7].to_vec();
        rom[equation + 3..equation + 7].copy_from_slice(&800_000f32.to_le_bytes());
        let mut accepted = 0;
        dynamic_points(&rom, &fll, &status, rated, |point| {
            assert!(point.rail.target_uv <= 800_000);
            accepted += 1;
            true
        });
        assert_eq!(accepted, 1);
        rom[equation + 3..equation + 7].copy_from_slice(&old);
        rom[thermal + 4] = 0;
        assert_eq!(mobile_voltage_ceiling(&rom), None);
        rom[thermal + 4] = u8::MAX;
        rom[policy + 10] = 0; // A TGP policy requires actual power feedback.
        dynamic_points(&rom, &fll, &status, rated, |_| panic!("ignored TGP"));
        assert_eq!(boost_operating_point(&rom, &fll, &status), Ok(rated));
    }

    #[test]
    fn gpc_slave_rejects_unrepresentable_pstate_limits() {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        let xbar = &mut fll[0x30..0x70];
        xbar[0] = 1;
        xbar[5] = 16;
        xbar[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
        xbar[0xc] = 1;
        xbar[0x10..0x14].copy_from_slice(&XBAR2CLK.to_le_bytes());

        for (min_mhz, max_mhz, expected) in [
            (1, 10, Err(NvStatus::NOT_SUPPORTED)),
            (0, 10, Err(NvStatus::NOT_SUPPORTED)),
            (26, 49, Err(NvStatus::NOT_SUPPORTED)),
            (25, 40, Ok(25_000)),
        ] {
            let bounds = ClockBounds {
                nominal_mhz: min_mhz,
                min_mhz,
                max_mhz,
            };
            assert_eq!(slave_frequency(&fll, XBAR2CLK, 6, 100, bounds), expected);
        }
    }

    #[test]
    #[ignore = "requires GP107 transition requests from NVIDIA's driver"]
    fn gp107_clock_transition_matches_stock() {
        let fixture =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        for (sequence, clocks, rail, ascending) in [
            (
                10,
                [278_000, 1_088_000, 1_088_000],
                [668_750, 668_750],
                false,
            ),
            (
                17,
                [2_430_000, 2_379_000, 2_176_000],
                [743_750, 706_250],
                true,
            ),
            (
                22,
                [1_215_000, 1_215_000, 1_215_000],
                [706_250, 706_250],
                false,
            ),
        ] {
            let clocks = FllClocks {
                gpc_khz: clocks[0],
                xbar_khz: clocks[1],
                sys_khz: clocks[2],
            };
            let rail = LogicRail {
                target_uv: rail[0],
                minimum_uv: rail[1],
            };
            let mut packet = [0u8; REQUEST_BYTES];
            rail.voltage_request(VoltageAction::Validate, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{sequence:03}-0e-05.bin"))).unwrap(),
            );
            let set_number = sequence + if ascending { 2 } else { 1 };
            rail.voltage_request(VoltageAction::Set, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{set_number:03}-0e-02.bin"))).unwrap(),
            );
            let clock_number = sequence + if ascending { 1 } else { 2 };
            clocks.clock_request(rail, ascending, &mut packet).unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{clock_number:03}-0d-0b.bin")))
                    .unwrap(),
            );
        }
    }

    #[test]
    #[ignore = "requires the board ROM, the NVIDIA FLL group, and evaluated clock fixture"]
    fn gp107_boost_operating_point_matches_stock() {
        let file = |name| std::fs::read(std::env::var_os(name).unwrap()).unwrap();
        let mut rom = file("GP107_BOARD_ROM");
        let status = file("GP107_STOCK_VF_STATUS");
        let groups =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let fll = std::fs::read(groups.join("group_0d_04_07ebc0.bin")).unwrap();
        let point = boost_operating_point(&rom, &fll, &status).unwrap();
        let requests =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        let expected = std::fs::read(requests.join("rpc-018-0d-0b.bin")).unwrap();
        let mut actual = [0; REQUEST_BYTES];
        point
            .clocks
            .clock_request(point.rail, true, &mut actual)
            .unwrap();
        assert_eq!(actual.as_slice(), expected);

        let bit = rom_bit::locate(&rom, 0).unwrap();
        let token = rom_bit::find_bit_token(&rom, bit.offset, rom_bit::BitTokenId::Clock)
            .unwrap()
            .unwrap();
        let rom_bit::BitClockPtrs::V2 {
            clocks_table_ptr,
            clock_programming_ptr,
            ..
        } = rom_bit::parse_bit_clock_ptrs(&rom, &token).unwrap()
        else {
            panic!("expected a version 2 GP107 clock token");
        };
        // VBIOS clock table v0x10 has 7 header bytes and 9 bytes per domain.
        let xbar_master = clocks_table_ptr as usize + 7 + usize::from(XBAR_DOMAIN) * 9 + 3;
        rom[xbar_master] = MEMORY_DOMAIN;
        assert_eq!(
            boost_operating_point(&rom, &fll, &status),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let memory = active_memory_point(&rom, &status);
        // The clock-program table has an 8-byte header and 27-byte entries.
        let program = clock_programming_ptr as usize + 8 + usize::from(memory.0) * 27;
        rom[program] &= 0xf0; // VBIOS usage 0 is a ratio master.
        let ratio = program + 13;
        let memory_ratio = 60;
        rom[ratio..ratio + 3].copy_from_slice(&[XBAR_DOMAIN, memory_ratio, 0]);
        let updated = boost_operating_point(&rom, &fll, &status).unwrap();
        assert_ne!(updated.clocks.xbar_khz, point.clocks.xbar_khz);
        assert_eq!(updated.clocks.gpc_khz, point.clocks.gpc_khz);
        assert_eq!(updated.clocks.sys_khz, point.clocks.sys_khz);
        let scale = gp107_clock_fll::frequency_scale(&fll, XBAR2CLK, None).unwrap();
        assert_eq!(
            updated.clocks.xbar_khz,
            1000 * scale.round_down(
                (u32::from(memory.1.frequency_mhz) * u32::from(memory_ratio) / 100) as u16
            )
        );
    }

    fn active_memory_point(rom: &[u8], status: &[u8]) -> (u8, VfPair) {
        let pstates = ClockPstates::from_rom(rom).unwrap();
        let active = pstates
            .state_by_id(pstates.boost_clock(0).unwrap().pstate_id)
            .unwrap();
        point_at_or_above(
            &ClockDomains::from_rom(rom).unwrap(),
            &ClockPrograms::from_rom(rom).unwrap(),
            status,
            MEMORY_DOMAIN,
            active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz,
        )
        .unwrap()
    }
}
