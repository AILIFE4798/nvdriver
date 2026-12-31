//! GP100 (Tesla P100) VBIOS performance-table access shared by the GP100
//! table parsers in `gp100_voltage`, `gp100_clock_tables` and
//! `gp100_perf_tables`.
//!
//! The GP107 parsers (`gp107_*`) are fused with GP107 PMU payload layouts
//! and reject the P100 shapes. The GP100 parsers are parse-only: they check
//! the table shapes the two known P100 BIOS images use (86.00.41.00.06 and
//! 86.00.4d.00.01), cross-check indices between tables, keep the raw fields
//! and build nothing for the PMU. Field layouts follow the open nvgpu
//! `include/nvgpu/bios.h` (VBIOS 1.x clock, FLL, VIN, frequency-controller,
//! VFE 3.x, P-state 5.x, voltage 1.x and thermal 1.x tables) unless a field
//! comment says otherwise.
//!
//! All parsers take a [`Gp100Rom`], which owns the BIT lookups. The ROM is
//! the legacy image as read from the PROM window (image 0 at offset 0); BIT
//! table pointers are image offsets.

use super::rom_bit;

/// One VBIOS table, for error reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Bit,
    Gpio,
    VoltDevice,
    VoltRail,
    VoltPolicy,
    ClockDomains,
    ClockPrograms,
    Fll,
    Vin,
    FreqControllers,
    Pstates,
    BaseClocks,
    Vfe,
    VfieldFields,
    VfieldRegisters,
    ThermDevices,
    ThermChannels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No valid BIT header.
    NoBit,
    /// A required BIT token is missing (token id).
    MissingToken(u8),
    /// A BIT token has a version this code does not parse (token id, version).
    TokenVersion(u8, u8),
    /// A table pointer is zero.
    NullPointer(Table),
    /// A table or record runs past the end of the ROM.
    Truncated(Table),
    /// The table header is not a P100 shape.
    Header(Table),
    /// A record is not a P100 shape (table, record index).
    Record(Table, u8),
    /// A record refers to a missing or disabled entry (table, record index).
    Reference(Table, u8),
}

pub type Result<T> = core::result::Result<T, Error>;

pub(super) fn u16_at(bytes: &[u8], at: usize) -> u16 {
    crate::le::idx::u16(bytes, at)
}

pub(super) fn u24_at(bytes: &[u8], at: usize) -> u32 {
    u32::from(crate::le::idx::u16(bytes, at)) | (u32::from(bytes[at + 2]) << 16)
}

pub(super) fn u32_at(bytes: &[u8], at: usize) -> u32 {
    crate::le::idx::u32(bytes, at)
}

/// The BIT tokens the GP100 performance tables hang from.
#[derive(Clone, Copy)]
pub struct Gp100Rom<'a> {
    rom: &'a [u8],
    clock: &'a [u8],
    perf: &'a [u8],
    virt: &'a [u8],
}

impl<'a> Gp100Rom<'a> {
    /// Locate BIT and its `C` v2, `P` v2 and `V` v1 tokens.
    pub fn new(rom: &'a [u8]) -> Result<Self> {
        let offset = rom_bit::locate_validated(rom)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or(Error::NoBit)?;
        let token = |id: rom_bit::BitTokenId, version: u8, min: u16| -> Result<&'a [u8]> {
            let entry = rom_bit::find_bit_token(rom, offset, id)
                .map_err(|_| Error::NoBit)?
                .ok_or(Error::MissingToken(id as u8))?;
            if entry.data_version != version || entry.data_size < min {
                return Err(Error::TokenVersion(id as u8, entry.data_version));
            }
            let start = entry.data_ptr as usize;
            rom.get(start..start + usize::from(entry.data_size))
                .ok_or(Error::Truncated(Table::Bit))
        };
        Ok(Self {
            rom,
            // C v2 must reach the frequency-controller pointer at 0x18.
            clock: token(rom_bit::BitTokenId::Clock, 2, 0x1c)?,
            // P v2 must reach the voltage policy pointer at 0x70.
            perf: token(rom_bit::BitTokenId::Perf, 2, 0x74)?,
            // V v1: vfield table and vfield register table pointers.
            virt: token(rom_bit::BitTokenId::Virtual, 1, 4)?,
        })
    }

    pub fn bytes(&self) -> &'a [u8] {
        self.rom
    }

    fn at(&self, table: Table, address: usize) -> Result<&'a [u8]> {
        if address == 0 {
            return Err(Error::NullPointer(table));
        }
        self.rom.get(address..).ok_or(Error::Truncated(table))
    }

    /// A table addressed by a 32-bit pointer in BIT `C` v2.
    pub(super) fn clock_table(&self, table: Table, pointer: usize) -> Result<&'a [u8]> {
        self.at(table, u32_at(self.clock, pointer) as usize)
    }

    /// A table addressed by a 32-bit pointer in BIT `P` v2.
    pub(super) fn perf_table(&self, table: Table, pointer: usize) -> Result<&'a [u8]> {
        self.at(table, u32_at(self.perf, pointer) as usize)
    }

    /// A table addressed by a 16-bit pointer in BIT `V` v1.
    pub(super) fn virtual_table(&self, table: Table, pointer: usize) -> Result<&'a [u8]> {
        self.at(table, usize::from(u16_at(self.virt, pointer)))
    }

    /// The DCB GPIO table, through the DCB pointer at image offset 0x36.
    pub(super) fn gpio_table(&self) -> Result<&'a [u8]> {
        let dcb = usize::from(u16_at(
            self.rom.get(..0x38).ok_or(Error::Truncated(Table::Gpio))?,
            0x36,
        ));
        let header = self
            .at(Table::Gpio, dcb)?
            .get(..12)
            .ok_or(Error::Truncated(Table::Gpio))?;
        // DCB 4.1 with its signature; the GPIO pointer is at DCB+0x0a.
        if header[0] != 0x41
            || header[1] < 12
            || !crate::le::idx::eq(&header[6..10], &[0xcb, 0xbd, 0xdc, 0x4e])
        {
            return Err(Error::Header(Table::Gpio));
        }
        self.at(Table::Gpio, usize::from(u16_at(header, 10)))
    }
}

/// Every table the GP100 clock and voltage flow reads, checked against each
/// other: clock domains own the programs, FLLs and controllers; P-states
/// have one clock entry per domain; VFE equation indices named by the
/// voltage rails, policy, programs and FLLs exist; VFE temperature
/// variables name a thermal channel.
pub struct Gp100Tables<'a> {
    pub gpio: super::gp100_voltage::GpioVoltage,
    pub voltage: super::gp100_voltage::VoltageTables,
    pub clocks: super::gp100_clock_tables::ClockTables,
    pub pstates: super::gp100_perf_tables::Pstates,
    pub base_clocks: super::gp100_perf_tables::BaseClocks<'a>,
    pub thermal: super::gp100_perf_tables::Thermal<'a>,
    pub vfe: super::gp100_perf_tables::Vfe<'a>,
}

impl<'a> Gp100Tables<'a> {
    pub fn from_rom(rom: &Gp100Rom<'a>) -> Result<Self> {
        use super::{
            gp100_clock_tables as clock, gp100_perf_tables as perf, gp100_voltage as volt,
        };
        let gpio = volt::gpio_voltage(rom)?;
        let voltage = volt::VoltageTables::from_rom(rom)?;
        let clocks = clock::ClockTables::from_rom(rom)?;
        let pstates = perf::Pstates::from_rom(rom)?;
        let base_clocks = perf::BaseClocks::from_rom(rom, &pstates)?;
        let thermal = perf::Thermal::from_rom(rom)?;
        let vfe = perf::Vfe::from_rom(rom, &thermal)?;
        vfe.check_references(Table::VoltRail, voltage.rail_vfe_equations())?;
        vfe.check_references(Table::VoltPolicy, voltage.policy_vfe_equations())?;
        vfe.check_references(Table::ClockPrograms, clocks.programs.vfe_equations())?;
        vfe.check_references(Table::Fll, clocks.flls.vfe_equations())?;
        Ok(Self {
            gpio,
            voltage,
            clocks,
            pstates,
            base_clocks,
            thermal,
            vfe,
        })
    }
}

/// Split `count` records of `stride` bytes after a `header`-byte header.
pub(super) fn records(
    table: Table,
    data: &[u8],
    header: usize,
    stride: usize,
    count: usize,
) -> Result<&[u8]> {
    data.get(header..header + stride * count)
        .ok_or(Error::Truncated(table))
}

/// A version 0x10 table with `[version, header size, entry size, count]`.
/// The header size and entry size must be exactly the given ones.
pub(super) fn table_v10<'a>(
    table: Table,
    data: &'a [u8],
    header: u8,
    strides: &[u8],
    max_count: u8,
) -> Result<(&'a [u8], &'a [u8], usize)> {
    let &[0x10, h, stride, count, ..] = data else {
        return Err(Error::Header(table));
    };
    if h != header || !strides.contains(&stride) || count == 0 || count > max_count {
        return Err(Error::Header(table));
    }
    let head = data
        .get(..usize::from(header))
        .ok_or(Error::Truncated(table))?;
    let body = records(
        table,
        data,
        usize::from(header),
        usize::from(stride),
        usize::from(count),
    )?;
    Ok((head, body, usize::from(stride)))
}

/// Synthetic GP100-shaped images for the unit tests. Only table headers
/// and a few hand-made records, no bytes from a real board.
#[cfg(test)]
pub(super) mod fixture {
    extern crate std;
    use std::vec::Vec;

    pub const BIT: usize = 0x40;
    pub const CLOCK: usize = 0x100;
    pub const PERF: usize = 0x140;
    pub const VIRT: usize = 0x1f0;
    pub const DCB: usize = 0x200;

    pub struct Image {
        pub rom: Vec<u8>,
        next: usize,
    }

    impl Image {
        /// An image with BIT `C` v2, `P` v2, `V` v1 and an empty DCB 4.1.
        pub fn new() -> Self {
            let mut rom = std::vec![0u8; 0x4000];
            rom[0] = 0x55;
            rom[1] = 0xaa;
            rom[0x36..0x38].copy_from_slice(&(DCB as u16).to_le_bytes());
            let header = [0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 3, 0];
            rom[BIT..BIT + 12].copy_from_slice(&header);
            let sum = header.iter().fold(0u8, |s, b| s.wrapping_add(*b));
            rom[BIT + 11] = 0u8.wrapping_sub(sum);
            for (index, (id, version, size, ptr)) in [
                (b'C', 2u8, 0x1cu16, CLOCK),
                (b'P', 2, 0x9c, PERF),
                (b'V', 1, 6, VIRT),
            ]
            .into_iter()
            .enumerate()
            {
                let at = BIT + 12 + index * 6;
                rom[at] = id;
                rom[at + 1] = version;
                rom[at + 2..at + 4].copy_from_slice(&size.to_le_bytes());
                rom[at + 4..at + 6].copy_from_slice(&(ptr as u16).to_le_bytes());
            }
            rom[DCB..DCB + 12]
                .copy_from_slice(&[0x41, 0x23, 0, 0, 0, 0, 0xcb, 0xbd, 0xdc, 0x4e, 0, 0]);
            Self { rom, next: 0x400 }
        }

        /// Append a table and return its address.
        pub fn put(&mut self, bytes: &[u8]) -> usize {
            let at = self.next;
            self.rom[at..at + bytes.len()].copy_from_slice(bytes);
            self.next = (at + bytes.len() + 0x0f) & !0x0f;
            at
        }

        pub fn clock_pointer(&mut self, pointer: usize, address: usize) {
            let at = CLOCK + pointer;
            self.rom[at..at + 4].copy_from_slice(&(address as u32).to_le_bytes());
        }

        pub fn perf_pointer(&mut self, pointer: usize, address: usize) {
            let at = PERF + pointer;
            self.rom[at..at + 4].copy_from_slice(&(address as u32).to_le_bytes());
        }

        pub fn virtual_pointer(&mut self, pointer: usize, address: usize) {
            let at = VIRT + pointer;
            self.rom[at..at + 2].copy_from_slice(&(address as u16).to_le_bytes());
        }

        pub fn gpio(&mut self, address: usize) {
            self.rom[DCB + 10..DCB + 12].copy_from_slice(&(address as u16).to_le_bytes());
        }
    }

    /// Header plus records, the usual v0x10 shape.
    pub fn table(header: &[u8], rows: &[&[u8]]) -> Vec<u8> {
        let mut out = header.to_vec();
        for row in rows {
            out.extend_from_slice(row);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::Image, *};

    #[test]
    fn gp100_rom_tokens_need_their_versions() {
        let mut image = Image::new();
        assert!(Gp100Rom::new(&image.rom).is_ok());
        // P v1 is the pre-Pascal layout.
        image.rom[fixture::BIT + 12 + 6 + 1] = 1;
        assert_eq!(
            Gp100Rom::new(&image.rom).err(),
            Some(Error::TokenVersion(b'P', 1))
        );
    }

    #[test]
    fn gp100_rom_skips_malformed_bit_signature() {
        let mut image = Image::new();
        image.rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\0");
        assert!(Gp100Rom::new(&image.rom).is_ok());
    }

    #[test]
    fn gp100_v10_table_shape_is_exact() {
        let data = [0x10, 6, 34, 2, 0, 0];
        let mut long = [0u8; 6 + 68];
        long[..6].copy_from_slice(&data);
        assert!(table_v10(Table::Fll, &long, 6, &[34, 42], 32).is_ok());
        assert_eq!(
            table_v10(Table::Fll, &long, 6, &[42], 32).err(),
            Some(Error::Header(Table::Fll))
        );
        assert_eq!(
            table_v10(Table::Fll, &long[..40], 6, &[34], 32).err(),
            Some(Error::Truncated(Table::Fll))
        );
        long[0] = 0x20;
        assert_eq!(
            table_v10(Table::Fll, &long, 6, &[34], 32).err(),
            Some(Error::Header(Table::Fll))
        );
    }
}
