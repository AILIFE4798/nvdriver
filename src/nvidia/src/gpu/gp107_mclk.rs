//! P2000 Mobile warm GDDR5 clock transitions, under the GP107 clock lease.
//!
//! The board must have been initialized already. The cold FBIO shadow-bank
//! scripts and training pattern upload have not been established. Only run on
//! the observed VBIOS, strap, idle display heads and trained P8 register state.
//! Retrain at idle before raising the logic rail to the P0 floor. Keep
//! it there until restore succeeds. No display takeover or cold POST here.

use super::{gm107_clock, gp106_mclk as pascal, pmu_fbq};
use nv_rs_abi::NvStatus;
use pmu_fbq::{FixedSurface, Io, Queue, Transport, INVALID_STATE};

mod p2000;

const SEQ_OFFSET: u32 = 0x0020_6f60;
const SEQ: FixedSurface = FixedSurface::SeqScript;
const EXIT: [[u8; 4]; 2] = [0x0002_0016_u32.to_le_bytes(), [0; 4]];

// BAR0 samples bracketing all three NVIDIA 580.196.07 SEQ submissions.
// Timing words match VBIOS BIT P RAMMAP slot 0, MemTweak rows 0 and 3.
// The GPIO state is the readback of MEM_VREF, not its output command.
const MEMORY: &[(u32, u32, u32)] = &[
    (0x1373f4, 0x1111, 0x12),
    (0x132000, 0x98010002, 0x98030001),
    (0x132024, 0x43b01, 0x53201),
    (0x132030, 0x1000000f, 0x02500004),
    (0x00d638, 0x7000, 0x2000),
    (0x9a065c, 0, 0x22),
    (0x9a08e0, 0, 0x11),
    (0x9a0978, 0x887a3e0f, 0x887e1e0f),
    (0x9a0698, 0x04040404, 0),
    (0x9a069c, 0x04040404, 0),
    (0x9a060c, 0xfd002050, 0xfd0020d0),
    (0x9a0248, 0x041455a6, 0x932e55a4),
    (0x9a0290, 0x0410190c, 0x1866a54b),
    (0x9a0294, 0x24310289, 0x29168297),
    (0x9a0298, 0x88050411, 0x88180a00),
    (0x9a029c, 0x2200194a, 0x220049ec),
    (0x9a02a0, 0xd3618032, 0xd5848032),
    (0x9a02a8, 0x0200860b, 0x0200860f),
    (0x9a02cc, 0x0a033900, 0x14113900),
];
const COMMON: &[(u32, u32)] = &[
    (0x88000, 0x1cba10de),
    (0x10ebb0, 0x40010d00),
    (0x132004, 0x10b01),
    (0x9a0eb0, 0x22222222),
    (0x137300, 0x20000103),
    (0x900974, 0),
    (0x904974, 0),
    (0x00d604, 0),
    (0x62c040, 0),
    (0x616340, 0),
    (0x616b40, 0),
    (0x617340, 0),
    (0x617b40, 0),
    (0x62c000, 0xffffff),
];
const RANK: [u32; 2] = [0x900050, 0x904050];

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum State {
    Unsupported,
    Idle,
    Trained,
    Transition,
    Raised,
}

pub struct MemoryClock {
    state: State,
    divider: u32,
}

impl MemoryClock {
    /// Match the entire PCIR image, including the timing, voltage and GPIO
    /// tables before using the captured sequence (stock divergence SD-332b).
    /// FNV-1a distinguishes revisions. No script is read from ROM.
    pub fn from_rom(rom: &[u8]) -> Self {
        let supported = rom.len() == 0x29600
            && rom.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
            }) == 0xe9fc_c812_b12a_fa95;
        Self {
            state: if supported {
                State::Idle
            } else {
                State::Unsupported
            },
            divider: 0,
        }
    }

    pub fn is_dirty(&self) -> bool {
        !matches!(self.state, State::Unsupported | State::Idle)
    }

    pub fn retrain(&mut self, io: &mut impl Io, transport: &mut Transport) -> Result<(), NvStatus> {
        self.retrain_inner(&mut Hardware(io, transport))
    }

    pub fn raise(&mut self, io: &mut impl Io, transport: &mut Transport) -> Result<(), NvStatus> {
        self.raise_inner(&mut Hardware(io, transport))
    }

    pub fn restore(&mut self, io: &mut impl Io, transport: &mut Transport) -> Result<(), NvStatus> {
        self.restore_inner(&mut Hardware(io, transport))
    }

    #[inline(never)]
    fn retrain_inner(&mut self, dev: &mut impl Device) -> Result<(), NvStatus> {
        match self.state {
            State::Unsupported | State::Raised => return Ok(()),
            State::Transition | State::Trained => return Err(INVALID_STATE),
            State::Idle => {}
        }
        self.divider = dev.read(pascal::CLOCK_CTRL_137270)?;
        if !matches!(self.divider, pascal::CLOCK_CTRL_P0 | pascal::CLOCK_CTRL_P8)
            || !matches_memory(dev, false)?
            || !matches_host(dev, false)?
        {
            self.state = State::Unsupported;
            return Ok(());
        }
        // Exercise the synchronous SEQ path before the first host write.
        dev.script(&EXIT)?;
        self.state = State::Transition;
        dev.write(pascal::CLOCK_CTRL_137270, pascal::CLOCK_CTRL_P8)?;
        set_rank(dev, false)?;
        run(dev, &p2000::RETRAIN, false)?;
        self.state = State::Trained;
        Ok(())
    }

    #[inline(never)]
    fn raise_inner(&mut self, dev: &mut impl Device) -> Result<(), NvStatus> {
        match self.state {
            State::Unsupported | State::Raised => return Ok(()),
            State::Trained => self.verify_trained(dev)?,
            State::Idle | State::Transition => return Err(INVALID_STATE),
        }
        self.state = State::Transition;
        latch(dev, true)?;
        run(dev, &p2000::RAISE, true)?;
        finish(dev, true, pascal::CLOCK_CTRL_P0)?;
        self.state = State::Raised;
        Ok(())
    }

    fn verify_trained(&self, dev: &mut impl Device) -> Result<(), NvStatus> {
        if !matches_memory(dev, false)?
            || !matches_host(dev, false)?
            || dev.read(pascal::CLOCK_CTRL_137270)? != pascal::CLOCK_CTRL_P8
        {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    #[inline(never)]
    fn restore_inner(&mut self, dev: &mut impl Device) -> Result<(), NvStatus> {
        if !self.is_dirty() {
            return Ok(());
        }
        // If the rail or FLL request failed, memory never left P8. Only
        // the host divider needs restoring, without another SEQ request.
        if self.state == State::Trained {
            self.verify_trained(dev)?;
            self.state = State::Transition;
            dev.write(pascal::CLOCK_CTRL_137270, self.divider)?;
            if dev.read(pascal::CLOCK_CTRL_137270)? != self.divider {
                return Err(INVALID_STATE);
            }
            self.state = State::Idle;
            return Ok(());
        }
        // Never submit a second script after a timeout or ambiguous ACK.
        // A caller cannot lower the rail or relinquish the PMU in that case.
        if self.state != State::Raised || !matches_memory(dev, true)? || !matches_host(dev, true)? {
            return Err(INVALID_STATE);
        }
        self.state = State::Transition;
        set_rank(dev, false)?;
        latch(dev, false)?;
        run(dev, &p2000::LOWER, false)?;
        finish(dev, false, self.divider)?;
        self.state = State::Idle;
        Ok(())
    }
}

trait Device {
    fn read(&mut self, reg: u32) -> Result<u32, NvStatus>;
    fn write(&mut self, reg: u32, value: u32) -> Result<(), NvStatus>;
    fn script(&mut self, words: &[[u8; 4]]) -> Result<(), NvStatus>;
}

struct Hardware<'a, I>(&'a mut I, &'a mut Transport);

impl<I: Io> Device for Hardware<'_, I> {
    fn read(&mut self, reg: u32) -> Result<u32, NvStatus> {
        let value = self.0.read32(reg)?;
        if super::hbm_clock::is_bus_error(value) {
            return Err(INVALID_STATE);
        }
        Ok(value)
    }
    fn write(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(reg, value)
    }

    #[inline(never)]
    fn script(&mut self, words: &[[u8; 4]]) -> Result<(), NvStatus> {
        let bytes = words.as_flattened();
        // _nv016035rm in 580.178.04 and _nv016037rm in 580.196.07 bound
        // script length to 0x700 and pass the size of the variable area at
        // +0x1c. Use synchronous completion as in SD-193 on the high queue.
        if bytes.is_empty()
            || bytes.len() > 0x700
            || self.1.has_failed()
            || self.1.has_unretired_reply()
        {
            return Err(INVALID_STATE);
        }
        let status = self.1.try_acquire_fixed_surface(self.0, SEQ)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        self.0.surface_write(SEQ_OFFSET, bytes)?;
        for (index, word) in words.iter().enumerate() {
            let mut got = [0u8; 4];
            self.0
                .surface_read(SEQ_OFFSET + index as u32 * 4, &mut got)?;
            if got != *word {
                return Err(INVALID_STATE);
            }
        }
        let mut rpc = [0u8; 32];
        rpc[1] = 2;
        crate::le::idx::copy(&mut rpc[24..28], &(bytes.len() as u32).to_le_bytes());
        rpc[28] = 0x38;
        let reply =
            self.1
                .execute_with_scratch_outcome(self.0, Queue::High, &mut rpc, 0, Some(SEQ));
        let status = reply.status?;
        if status != NvStatus::OK {
            return Err(status);
        }
        if !reply.published
            || !reply.has_clean_caller_reply()
            || self.1.has_failed()
            || self.1.is_fixed_surface_held(SEQ)
            || rpc[16] != 0
            || crate::le::idx::u32(&rpc, 20) != 0
        {
            return Err(INVALID_STATE);
        }
        Ok(())
    }
}

#[inline(never)]
fn matches_memory(dev: &mut impl Device, high: bool) -> Result<bool, NvStatus> {
    for &(reg, value) in COMMON {
        if dev.read(reg)? != value {
            return Ok(false);
        }
    }
    for &(reg, p8, p0) in MEMORY {
        if dev.read(reg)? != if high { p0 } else { p8 } {
            return Ok(false);
        }
    }
    let khz = gm107_clock::live_mclk_khz(|addr| dev.read(addr).ok());
    Ok(khz == Some(if high { 3_003_990 } else { 405_000 }))
}

// Both GP107 captures match the Pascal host fixups on these registers.
// Only the rank field changes; preserve each partition's calibration bits.
fn matches_host(dev: &mut impl Device, high: bool) -> Result<bool, NvStatus> {
    let entries = if high {
        &pascal::FBPA_04XX_P0
    } else {
        &pascal::FBPA_04XX_SAFE
    };
    for &(reg, value) in entries {
        if dev.read(reg)? != value {
            return Ok(false);
        }
    }
    for reg in RANK {
        if dev.read(reg)? & 0xff00 != if high { 0x1000 } else { 0x400 } {
            return Ok(false);
        }
    }
    Ok(dev.read(0x88150)? & 0x06000000 == 0
        && dev.read(0x8b980)? & 0x00ff0000 == 0
        && dev.read(0x8b900)? & 0xfc000000 == if high { 0xa8000000 } else { 0x50000000 })
}

fn latch(dev: &mut impl Device, high: bool) -> Result<(), NvStatus> {
    let entries = if high {
        &pascal::CLOCK_LATCH_RMW
    } else {
        &pascal::CLOCK_RESTORE_RMW
    };
    for &(reg, clear, set) in entries {
        let old = dev.read(reg)?;
        dev.write(reg, pascal::latch_rmw(old, clear, set))?;
    }
    Ok(())
}

fn set_rank(dev: &mut impl Device, high: bool) -> Result<(), NvStatus> {
    for reg in RANK {
        let old = dev.read(reg)?;
        dev.write(reg, (old & !0xff00) | if high { 0x1000 } else { 0x400 })?;
    }
    Ok(())
}

fn run(dev: &mut impl Device, script: &[[u8; 4]], high: bool) -> Result<(), NvStatus> {
    for (reg, value) in pascal::FBPA_04XX_SAFE {
        dev.write(reg, value)?
    }
    if high {
        dev.write(pascal::PLL_CTRL_REG, pascal::PLL_CTRL_P0)?
    }
    dev.write(pascal::SEQ_CTRL_REG, pascal::SEQ_CTRL_P8)?;
    dev.script(script)?;
    if !matches_memory(dev, high)? {
        return Err(INVALID_STATE);
    }
    Ok(())
}

fn finish(dev: &mut impl Device, high: bool, divider: u32) -> Result<(), NvStatus> {
    for (reg, value) in if high {
        pascal::FBPA_04XX_P0
    } else {
        pascal::FBPA_04XX_SAFE
    } {
        dev.write(reg, value)?;
    }
    set_rank(dev, high)?;
    dev.write(pascal::CLOCK_CTRL_137270, divider)?;
    if !matches_host(dev, high)? || dev.read(pascal::CLOCK_CTRL_137270)? != divider {
        return Err(INVALID_STATE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;

    struct Model {
        regs: BTreeMap<u32, u32>,
        scripts: std::vec::Vec<usize>,
        fail: Option<usize>,
        writes: u32,
    }

    fn warm() -> (MemoryClock, Model) {
        let clock = MemoryClock {
            state: State::Idle,
            divider: 0,
        };
        let mut regs = BTreeMap::from([
            (0x101000, 0x400080),
            (0x137320, 0),
            (0x132020, 0x20030001),
            (0x13202c, 0x300),
            (0x137270, 0x87100003),
            (0x900050, 0xff100447),
            (0x904050, 0xff100445),
            (0x88150, 0xe0000115),
            (0x8b980, 0x0200a043),
            (0x8b900, 0x53ff0000),
        ]);
        regs.extend(COMMON.iter().copied());
        regs.extend(MEMORY.iter().map(|&(a, b, _)| (a, b)));
        regs.extend(pascal::FBPA_04XX_SAFE);
        (
            clock,
            Model {
                regs,
                scripts: std::vec![],
                fail: None,
                writes: 0,
            },
        )
    }

    impl Device for Model {
        fn read(&mut self, reg: u32) -> Result<u32, NvStatus> {
            Ok(self.regs[&reg])
        }
        fn write(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            self.regs.insert(reg, value);
            Ok(())
        }

        fn script(&mut self, words: &[[u8; 4]]) -> Result<(), NvStatus> {
            self.scripts.push(words.len());
            if self.fail == Some(self.scripts.len()) {
                return Err(pmu_fbq::TIMEOUT);
            }
            if words == EXIT {
                return Ok(());
            }
            assert_eq!(self.regs[&0x137300], 0x20000103);
            for (reg, value) in pascal::FBPA_04XX_SAFE {
                assert_eq!(self.regs[&reg], value)
            }
            for reg in RANK {
                assert_eq!(self.regs[&reg] & 0xff00, 0x400)
            }
            let mut paused = false;
            let mut stops = 0;
            let mut polls = 0;
            let mut rest = words;
            while let Some(header) = rest.first() {
                let h = u32::from_le_bytes(*header);
                let (op, next) = rest.split_at((h >> 16) as usize);
                rest = next;
                match h & 0xffff {
                    0x20 => {
                        assert_eq!(op.len(), 3);
                        assert_eq!(u32::from_le_bytes(op[1]), u32::from(!paused));
                        paused = !paused;
                        stops += 1;
                    }
                    0x21 => {
                        assert_eq!(op.len() % 2, 1);
                        for pair in op[1..].as_chunks::<2>().0 {
                            let reg = u32::from_le_bytes(pair[0]);
                            let value = u32::from_le_bytes(pair[1]);
                            assert!(paused || matches!(reg, 0x62c000 | 0x9a0200));
                            // Model the read-only PLL lock and GPIO input flags.
                            let value = match (reg, value) {
                                (0x132000, 0x98010001) => 0x98030001,
                                (0x132000, 0x98030002) => 0x98010002,
                                (0xd638, 0x6000) => 0x2000,
                                (0xd638, 0x3000) => 0x7000,
                                (0xd604, 1) => 0,
                                (0x62c000, 0x0f0f0f00) => 0xffffff,
                                _ => value,
                            };
                            if let Some(target) = self.regs.get_mut(&reg) {
                                *target = value;
                            }
                        }
                    }
                    0x01 => match u32::from_le_bytes(op[1]) {
                        0x900974 => polls |= 1,
                        0x904974 => polls |= 2,
                        0x137390 => {}
                        _ => panic!(),
                    },
                    0x16 => assert!(rest.is_empty()),
                    0x00 | 0x0b | 0x13 | 0x15 | 0x22 | 0x2e | 0x34 => {}
                    _ => panic!("unknown sequencer opcode"),
                }
            }
            assert_eq!((stops, paused, polls), (2, false, 3));
            Ok(())
        }
    }

    #[test]
    fn warm_cycle_verifies_both_clock_routes_and_restores_host_fields() {
        let (mut clock, mut dev) = warm();
        let before = dev.regs.clone();
        clock.retrain_inner(&mut dev).unwrap();
        clock.raise_inner(&mut dev).unwrap();
        clock.raise_inner(&mut dev).unwrap();
        assert!(clock.is_dirty());
        assert_eq!(dev.regs[&0x900050], 0xff101047);
        assert_eq!(dev.regs[&0x904050], 0xff101045);
        assert_eq!(dev.regs[&0x8b900], 0xabff0000);
        clock.restore_inner(&mut dev).unwrap();
        clock.restore_inner(&mut dev).unwrap();
        assert!(!clock.is_dirty());
        assert_eq!(dev.scripts, [2, 154, 279, 251]);
        assert_eq!(dev.regs, before);
    }

    #[test]
    fn unknown_board_cold_entry_or_active_display_preserves_memory() {
        let (_, mut dev) = warm();
        MemoryClock::from_rom(&[]).retrain_inner(&mut dev).unwrap();
        assert_eq!(dev.writes, 0);
        assert!(dev.scripts.is_empty());
        for reg in [
            0x10ebb0, 0x132000, 0x616340, 0x9a0294, 0x904974, 0x9a065c, 0x8b980,
        ] {
            let (mut clock, mut dev) = warm();
            *dev.regs.get_mut(&reg).unwrap() ^= 0x10000;
            clock.retrain_inner(&mut dev).unwrap();
            assert_eq!(dev.writes, 0);
            assert!(dev.scripts.is_empty());
            assert!(!clock.is_dirty());
        }
    }

    #[test]
    fn aborted_core_raise_restores_divider_without_switching_memory() {
        let (mut clock, mut dev) = warm();
        let before = dev.regs.clone();
        assert_eq!(clock.raise_inner(&mut dev), Err(INVALID_STATE));
        assert_eq!(dev.writes, 0);
        clock.retrain_inner(&mut dev).unwrap();
        assert!(clock.is_dirty());
        assert_eq!(dev.regs[&0x137270], pascal::CLOCK_CTRL_P8);
        clock.restore_inner(&mut dev).unwrap();
        assert_eq!(dev.scripts, [2, 154]);
        assert_eq!(dev.regs, before);
        assert!(!clock.is_dirty());
    }

    #[test]
    fn training_failure_between_steps_prevents_switch_and_release() {
        let (mut clock, mut dev) = warm();
        clock.retrain_inner(&mut dev).unwrap();
        dev.regs.insert(0x904974, 1);
        assert_eq!(clock.raise_inner(&mut dev), Err(INVALID_STATE));
        assert_eq!(clock.restore_inner(&mut dev), Err(INVALID_STATE));
        assert_eq!(dev.scripts, [2, 154]);
        assert!(clock.is_dirty());
    }

    #[test]
    fn lost_sequence_reply_prevents_replay() {
        for fail in 1..=4 {
            let (mut clock, mut dev) = warm();
            dev.fail = Some(fail);
            let res = clock
                .retrain_inner(&mut dev)
                .and_then(|()| clock.raise_inner(&mut dev))
                .and_then(|()| clock.restore_inner(&mut dev));
            assert_eq!(res, Err(pmu_fbq::TIMEOUT));
            if fail == 1 {
                assert!(!clock.is_dirty());
                assert_eq!(dev.writes, 0);
            } else {
                assert!(clock.is_dirty());
                assert_eq!(clock.restore_inner(&mut dev), Err(INVALID_STATE));
                assert_eq!(clock.raise_inner(&mut dev), Err(INVALID_STATE));
            }
            assert_eq!(dev.scripts.len(), fail);
        }
    }

    #[test]
    #[ignore = "requires the captured P2000 Mobile ROM and three NVIDIA SEQ scripts"]
    fn p2000_rom_and_sequence_match() {
        let mut rom = std::fs::read(std::env::var_os("GP107_BOARD_ROM").unwrap()).unwrap();
        rom.truncate(0x29600);
        assert_eq!(MemoryClock::from_rom(&rom).state, State::Idle);
        let path = std::path::PathBuf::from(std::env::var_os("GP107_SEQ_DIR").unwrap());
        for (i, words) in [
            p2000::RETRAIN.as_slice(),
            p2000::RAISE.as_slice(),
            p2000::LOWER.as_slice(),
        ]
        .iter()
        .enumerate()
        {
            let file = std::fs::read(path.join(std::format!("seq-{:03}.bin", i + 1))).unwrap();
            assert_eq!(file, words.as_flattened());
        }
        rom[0x1ac8c] ^= 1;
        assert_eq!(MemoryClock::from_rom(&rom).state, State::Unsupported);
    }
}
