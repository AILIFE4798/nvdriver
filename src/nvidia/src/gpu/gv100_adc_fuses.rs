//! GV100 BAR0 fuse calibration for the PMU CLK_ADC group.

use super::{bar0_poll::is_pri_fault_word, registers::RegisterIo};
use nv_rs_abi::NvStatus;

const CAL_ENABLE: u32 = 0x02_162c;
const CAL_REV: u32 = 0x02_164c;
const UNCALIBRATED: u32 = 0x007f_ffff;

// (ADC ID, BAR0 register, fuse mask), in CLK_ADC slot order.
// The fuse HAL (_nv029006rm / _nv029007rm) exposes 28 bits for GPC0
// and 23 for the other slots. _nv019783rm compares the masked word.
const ADC_FUSES: [(u8, u32, u32); 7] = [
    (3, 0x02_1650, 0x0fff_ffff), // GPC0
    (4, 0x02_1654, 0x007f_ffff), // GPC1
    (5, 0x02_1658, 0x007f_ffff), // GPC2
    (6, 0x02_165c, 0x007f_ffff), // GPC3
    (7, 0x02_1660, 0x007f_ffff), // GPC4
    (8, 0x02_1664, 0x007f_ffff), // GPC5
    (0, 0x02_1668, 0x007f_ffff), // SHARED
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdcCalEntry {
    pub adc_id: u8,
    pub offset: i8,
    pub gain: i8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gv100AdcCalibration {
    pub cal_rev: u8,
    /// GPC0 through GPC5, followed by SHARED.
    pub entries: [AdcCalEntry; ADC_FUSES.len()],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdcFuseError {
    Read { reg: u32, status: NvStatus },
    PriFault { reg: u32, word: u32 },
    Disabled,
    Uncalibrated { adc_id: u8 },
}

fn read_adc_fuse_word(io: &mut impl RegisterIo, reg: u32) -> Result<u32, AdcFuseError> {
    let word = io
        .read32(reg)
        .map_err(|status| AdcFuseError::Read { reg, status })?;
    // Check the full BAR0 word before masking off any PRI fault bits.
    if is_pri_fault_word(word) {
        return Err(AdcFuseError::PriFault { reg, word });
    }
    Ok(word)
}

/// Read the GV100 fuses through the caller's BAR0 mapping. A failed check
/// returns an error before any further reads and yields no partial calibration.
pub fn read_adc_calibration(io: &mut impl RegisterIo) -> Result<Gv100AdcCalibration, AdcFuseError> {
    // _nv019803rm uses bit 1 of the calibration-enable fuse.
    if read_adc_fuse_word(io, CAL_ENABLE)? & (1 << 1) == 0 {
        return Err(AdcFuseError::Disabled);
    }
    // _nv019800rm saves the three-bit revision without comparing its value.
    let cal_rev = (read_adc_fuse_word(io, CAL_REV)? & 0x7) as u8;

    let mut entries = [AdcCalEntry {
        adc_id: 0,
        offset: 0,
        gain: 0,
    }; ADC_FUSES.len()];
    for (entry, &(adc_id, reg, mask)) in entries.iter_mut().zip(&ADC_FUSES) {
        let fuse = read_adc_fuse_word(io, reg)? & mask;
        if fuse == UNCALIBRATED {
            return Err(AdcFuseError::Uncalibrated { adc_id });
        }
        *entry = AdcCalEntry {
            adc_id,
            // _nv019783rm sign-extends [6:0] and [20:16].
            offset: ((fuse as u8) << 1) as i8 >> 1,
            gain: (((fuse >> 16) as u8) << 3) as i8 >> 3,
        };
    }

    Ok(Gv100AdcCalibration { cal_rev, entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGS: [u32; 9] = [
        0x02162c, 0x02164c, 0x021650, 0x021654, 0x021658, 0x02165c, 0x021660, 0x021664, 0x021668,
    ];
    const ADC_IDS: [u8; 7] = [3, 4, 5, 6, 7, 8, 0];

    struct Fuses {
        words: [Result<u32, NvStatus>; REGS.len()],
        reads: usize,
    }

    impl Fuses {
        fn new() -> Self {
            let mut words = [Ok(0); REGS.len()];
            words[0] = Ok(2);
            Self { words, reads: 0 }
        }
    }

    impl RegisterIo for Fuses {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert_eq!(offset, REGS[self.reads]);
            let word = self.words[self.reads];
            self.reads += 1;
            word
        }

        fn write32(&mut self, offset: u32, _: u32) -> Result<(), NvStatus> {
            panic!("unexpected BAR0 write to {offset:#x}");
        }
    }

    #[test]
    fn sign_extends_both_fields() {
        let mut io = Fuses::new();
        for (slot, word) in [0x0010_0040, 0x001f_007f, 0, 0x000f_003f]
            .into_iter()
            .enumerate()
        {
            // Set unused bits next to both fields.
            io.words[slot + 2] = Ok(word | 0x0040_ff80);
        }
        let cal = read_adc_calibration(&mut io).unwrap();
        assert_eq!(
            cal.entries.map(|entry| (entry.offset, entry.gain))[..4],
            [(-64, -16), (-1, -1), (0, 0), (63, 15)]
        );
    }

    #[test]
    fn refuses_io_errors_and_pri_faults_at_each_register() {
        let status = NvStatus::INVALID_ARGUMENT;
        for (index, reg) in REGS.into_iter().enumerate() {
            for (word, error) in [
                (Err(status), AdcFuseError::Read { reg, status }),
                (
                    Ok(0xbadf_ffff),
                    AdcFuseError::PriFault {
                        reg,
                        word: 0xbadf_ffff,
                    },
                ),
                (
                    Ok(u32::MAX),
                    AdcFuseError::PriFault {
                        reg,
                        word: u32::MAX,
                    },
                ),
            ] {
                let mut io = Fuses::new();
                io.words[index] = word;
                assert_eq!(read_adc_calibration(&mut io), Err(error));
                assert_eq!(io.reads, index + 1);
            }
        }
    }

    #[test]
    fn requires_calibration_enable_bit() {
        for word in [0, 1] {
            let mut io = Fuses::new();
            io.words[0] = Ok(word);
            assert_eq!(read_adc_calibration(&mut io), Err(AdcFuseError::Disabled));
            assert_eq!(io.reads, 1);
        }
    }

    #[test]
    fn retains_all_three_bit_revisions() {
        for rev in 0..8 {
            let mut io = Fuses::new();
            io.words[1] = Ok(0x8000_00f8 | rev);
            assert_eq!(read_adc_calibration(&mut io).unwrap().cal_rev, rev as u8);
            assert_eq!(io.reads, REGS.len());
        }
    }

    #[test]
    fn applies_each_slot_mask_before_checking_sentinel() {
        for (slot, adc_id) in ADC_IDS.into_iter().enumerate() {
            for word in [0x007f_ffff, 0x807f_ffff] {
                let mut io = Fuses::new();
                io.words[slot + 2] = Ok(word);
                assert_eq!(
                    read_adc_calibration(&mut io),
                    Err(AdcFuseError::Uncalibrated { adc_id })
                );
                assert_eq!(io.reads, slot + 3);
            }
        }

        // Bit 23 survives GPC0's wider mask, so this word is calibrated.
        let mut io = Fuses::new();
        io.words[2] = Ok(0x00ff_ffff);
        let gpc0 = read_adc_calibration(&mut io).unwrap().entries[0];
        assert_eq!((gpc0.offset, gpc0.gain), (-1, -1));
    }

    #[test]
    fn decodes_synthetic_words_for_all_three_stock_capture_sets() {
        // Signed CLK_ADC pairs extracted by NVD-450's verify_unit_clk.py.
        let cases = [
            [
                (6, 0),
                (6, 3),
                (0, 4),
                (-58, 2),
                (-57, 0),
                (-46, -12),
                (-58, -11),
            ],
            [(6, 4), (-57, 0), (-47, 2), (3, 3), (33, 9), (22, 0), (0, 0)],
            [
                (-59, -11),
                (28, 3),
                (6, 5),
                (7, 0),
                (-59, -13),
                (-39, -10),
                (12, 0),
            ],
        ];
        for pairs in cases {
            let mut io = Fuses::new();
            for (word, (offset, gain)) in io.words[2..].iter_mut().zip(pairs) {
                *word = Ok((offset as u32 & 0x7f) | ((gain as u32 & 0x1f) << 16));
            }
            let cal = read_adc_calibration(&mut io).unwrap();
            assert_eq!(cal.entries.map(|entry| entry.adc_id), ADC_IDS);
            assert_eq!(cal.entries.map(|entry| (entry.offset, entry.gain)), pairs);
        }
    }
}
