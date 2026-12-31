extern crate std;
use super::*;
use crate::gpu::rom_descriptors::parse_owned_gv100;
use std::vec::Vec;

struct LocateCase {
    spec: [u32; 31],
    status: u32,
    offset: u32,
    size: u32,
    device: bool,
    kind: u32,
    reads: usize,
    digest: u64,
}
include!("inforom_locate_vectors.rs");

// Same constants as tools/generate_inforom_locate_oracle.py.
const WINDOW: usize = 0x60000;
const SENTINEL: u32 = 0xa5a5_a5a5;
const PMGR: u32 = 1;
const VBIOS_PATH: u32 = 2;
const SPI_FLAG: u32 = 4;
const SPI_DEVICE: u32 = 8;
const LOST: u32 = 0x10;
/// `_nv037083rm`'s status for a closed gate or no record.
const NOT_SUPPORTED: u32 = NvStatus::NOT_SUPPORTED.0;

fn put32(data: &mut [u8], at: u32, value: u32) {
    data[at as usize..at as usize + 4].copy_from_slice(&value.to_le_bytes());
}

/// The generator's synthetic default-view PROM window.
fn window(spec: &[u32; 31]) -> Vec<u8> {
    let mut data: Vec<u8> = (0..WINDOW).map(|i| (i * 7 + 19) as u8).collect();
    for n in 0..spec[2] as usize {
        let [rel, ext, _code, magic, kind, delta, size] = spec[3 + 7 * n..10 + 7 * n] else {
            unreachable!()
        };
        if magic == 0 {
            continue;
        }
        let record = rel.wrapping_add(ext);
        put32(&mut data, record, magic);
        put32(&mut data, record + 4, delta);
        data[record as usize + 10..record as usize + 12]
            .copy_from_slice(&(kind as u16).to_le_bytes());
        put32(&mut data, record.wrapping_add(delta).wrapping_add(10), size);
    }
    data
}

fn descriptors(spec: &[u32; 31]) -> Vec<Descriptor> {
    (0..spec[2] as usize)
        .map(|n| Descriptor {
            relative_offset: spec[3 + 7 * n],
            bytes: 0,
            extension_offset: spec[4 + 7 * n],
            code_type: spec[5 + 7 * n] as u8,
        })
        .collect()
}

/// The generator's flag bits as the stock gate state.
fn gates(flags: u32) -> Gates {
    Gates {
        pmgr: flags & PMGR != 0,
        vbios_path: flags & VBIOS_PATH != 0,
        spi_flag: flags & SPI_FLAG != 0,
        spi_device: flags & SPI_DEVICE != 0,
    }
}

/// `_nv037083rm`'s observable result for one case: the gates around the walk are
/// modelled here, the walk and the alignment check are the code under test. Returns
/// (status, offset, size, device written, type, BAR0 dword addresses read).
fn model(spec: &[u32; 31]) -> (u32, u32, u32, bool, u32, Vec<u32>) {
    let [e208, flags, ..] = *spec;
    let mut reads = Vec::new();
    let untouched = (NOT_SUPPORTED, SENTINEL, SENTINEL, false, SENTINEL);
    let gates = gates(flags);
    if !gates.admit_walk() {
        let (s, o, z, d, k) = untouched;
        return (s, o, z, d, k, reads);
    }
    let data = window(spec);
    // `_nv054392rm` mode 3: one aligned dword read, two when the value crosses one.
    let found = locate(&descriptors(spec), &mut |offset, width| {
        let aligned = offset & !3;
        reads.push(0x30_0000 + aligned);
        if (offset & 3) + width > 4 {
            reads.push(0x30_0000 + aligned + 4);
        }
        let bytes = &data[offset as usize..offset as usize + width as usize];
        Ok::<u32, ()>(bytes.iter().rev().fold(0, |v, b| (v << 8) | u32::from(*b)))
    })
    .unwrap();
    let Some(location) = found else {
        let (s, o, z, d, k) = untouched;
        return (s, o, z, d, k, reads);
    };
    let (offset, size) = (location.offset, location.size);
    if !gates.admit_device() {
        return (NOT_SUPPORTED, offset, size, false, SENTINEL, reads);
    }
    if flags & LOST != 0 {
        // `_nv051772rm` refuses before it reads 0xe208; stock maps that to 0x40.
        return (MISALIGNED.0, offset, size, true, 1, reads);
    }
    reads.push(IFR_OFFSET_REGISTER);
    let status = match location.flash_offset(ifr_prefix(e208)) {
        Ok(_) => 0,
        Err(status) => status.0,
    };
    (status, offset, size, true, 1, reads)
}

#[test]
fn original_locate_cases_match() {
    for (index, case) in LOCATE_CASES.iter().enumerate() {
        let (status, offset, size, device, kind, reads) = model(&case.spec);
        assert_eq!(
            (status, offset, size, device, kind),
            (case.status, case.offset, case.size, case.device, case.kind),
            "case {index} {:x?}",
            case.spec
        );
        let digest = reads
            .iter()
            .flat_map(|r| r.to_le_bytes())
            .fold(0xcbf29ce484222325u64, |sum, b| {
                (sum ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
        assert_eq!(
            (reads.len(), digest),
            (case.reads, case.digest),
            "case {index} reads"
        );
    }
}

#[test]
fn dcb_version_gate_matches_stock_spi_setup_threshold() {
    assert!(!crate::gpu::rom_dcb::admits_inforom(0x3f));
    assert!(!crate::gpu::rom_dcb::admits_inforom(0x30));
    assert!(crate::gpu::rom_dcb::admits_inforom(0x40));
    assert!(crate::gpu::rom_dcb::admits_inforom(0x41));
}

#[test]
fn inforom_dcb_pointer_and_version_reader_fails_closed() {
    use crate::gpu::rom_dcb::inforom_version;

    let check = |image: &[u8]| {
        inforom_version(&mut |offset, width| {
            let start = offset as usize;
            let end = start.checked_add(width as usize).ok_or(())?;
            let bytes = image.get(start..end).ok_or(())?;
            Ok(bytes.iter().enumerate().fold(0u32, |value, (n, byte)| {
                value | (u32::from(*byte) << (n * 8))
            }))
        })
    };

    let mut image = std::vec![0; 0x50];
    image[0x36..0x38].copy_from_slice(&0x40u16.to_le_bytes());
    image[0x40] = 0x3f;
    assert_eq!(check(&image), Ok(None));
    image[0x40] = 0x40;
    assert_eq!(check(&image), Ok(Some(0x40)));
    image[0x40] = 0x41;
    assert_eq!(check(&image), Ok(Some(0x41)));

    image[0x36..0x38].copy_from_slice(&0u16.to_le_bytes());
    assert_eq!(check(&image), Ok(None));
    image[0x36..0x38].copy_from_slice(&0x20u16.to_le_bytes());
    assert_eq!(check(&image), Ok(None));
    image[0x36..0x38].copy_from_slice(&0x80u16.to_le_bytes());
    assert_eq!(check(&image), Err(()));
    assert_eq!(check(&image[..0x37]), Err(()));
}

#[test]
fn dcb_pointer_and_version_faults_rejected_through_production_reader() {
    use crate::gpu::{
        registers::RegisterIo,
        rom::{PromSelection, PROM_BASE},
        rom_dcb::inforom_version,
        rom_prom::Reader,
        RuntimeVariant,
    };

    struct MockProm {
        image: std::vec::Vec<u8>,
        fault: Option<(u32, u32)>,
    }
    impl RegisterIo for MockProm {
        fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
            if let Some((fault_offset, value)) = self.fault
                && offset == PROM_BASE + fault_offset
            {
                return Ok(value);
            }
            let image_offset = usize::try_from(
                offset
                    .checked_sub(PROM_BASE)
                    .ok_or(nv_rs_abi::NvStatus(1))?,
            )
            .map_err(|_| nv_rs_abi::NvStatus(1))?;
            let end = image_offset.checked_add(4).ok_or(nv_rs_abi::NvStatus(1))?;
            let bytes = self
                .image
                .get(image_offset..end)
                .ok_or(nv_rs_abi::NvStatus(1))?;
            Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), nv_rs_abi::NvStatus> {
            panic!("DCB version gate must not write PROM registers")
        }
    }

    let selection = PromSelection::select_for_inforom(0x13, 0, RuntimeVariant::PfMonolithic)
        .expect("Pascal PROM selection");
    let read = |io: &mut MockProm| {
        let mut reader = Reader::new(selection, io);
        inforom_version(&mut |offset, width| reader.read(offset, width))
    };

    // Each lane exercises the production Reader's aligned read32 and byte extraction.
    for alignment in 0..4u32 {
        let dcb_offset = 0x40 + alignment;
        let mut image = std::vec![0; 0x100];
        image[0x36..0x38].copy_from_slice(&(dcb_offset as u16).to_le_bytes());
        image[dcb_offset as usize] = 0x42;
        let mut io = MockProm { image, fault: None };
        assert_eq!(read(&mut io), Ok(Some(0x42)), "alignment {alignment}");

        // The selected byte is admission-valid in every lane, so only the raw-word
        // PRI check can refuse this sample.
        for fault_word in [u32::MAX, 0xbadf_4242] {
            let mut image = std::vec![0; 0x100];
            image[0x36..0x38].copy_from_slice(&(dcb_offset as u16).to_le_bytes());
            let mut io = MockProm {
                image,
                fault: Some((0x40, fault_word)),
            };
            assert_eq!(
                read(&mut io),
                Ok(None),
                "faulted version {fault_word:#010x} at alignment {alignment}"
            );
        }
    }

    // A pointer-only fault yields an in-range 0xbadf pointer. The byte at that
    // resulting ROM offset is a valid version, so the pointer check is decisive.
    let mut image = std::vec![0; 0xbadf + 4];
    image[0xbadf] = 0x42;
    let mut io = MockProm {
        image,
        fault: Some((0x34, 0xbadf_0000)),
    };
    assert_eq!(
        read(&mut io),
        Ok(None),
        "pointer-only PRI fault was admitted"
    );

    // The final byte in a word keeps the same single-word, bounded read contract.
    let mut image = std::vec![0; 0x44];
    image[0x36..0x38].copy_from_slice(&0x43u16.to_le_bytes());
    image[0x43] = 0x41;
    let mut io = MockProm { image, fault: None };
    assert_eq!(read(&mut io), Ok(Some(0x41)));
}

/// The P40 (#1468) and V100 (b3 trace) observations as the oracle cases encode them.
#[test]
fn observed_tesla_layouts_give_the_observed_superblock_offsets() {
    let first = |rel: u32| {
        LOCATE_CASES
            .iter()
            .find(|c| c.spec[0] == 0xa01 && c.spec[1] == 15 && c.spec[2] == 2 && c.spec[3] == rel)
            .unwrap()
    };
    let p40 = first(0x38000);
    let v100 = first(0x3e800);
    for (case, located, flash, size) in [
        (p40, 0x39600, 0x3a000, 0x8000),
        (v100, 0x40600, 0x41000, 0xb000),
    ] {
        assert_eq!((case.status, case.offset, case.size), (0, located, size));
        let data = window(&case.spec);
        let location = locate(&descriptors(&case.spec), &mut |offset, width| {
            let bytes = &data[offset as usize..offset as usize + width as usize];
            Ok::<u32, ()>(bytes.iter().rev().fold(0, |v, b| (v << 8) | u32::from(*b)))
        })
        .unwrap()
        .unwrap();
        assert_eq!(location.flash_offset(ifr_prefix(0xa01)), Ok(flash));
    }
}

/// One synthetic image: 55 AA, PCIR at 0x40 (length 0x18), `blocks` 512-byte blocks.
fn image(data: &mut [u8], at: usize, blocks: u16, code: u8, last: bool) {
    data[at..at + 2].copy_from_slice(&[0x55, 0xaa]);
    data[at + 0x18..at + 0x1a].copy_from_slice(&0x40u16.to_le_bytes());
    data[at + 0x40..at + 0x44].copy_from_slice(b"PCIR");
    data[at + 0x4a..at + 0x4c].copy_from_slice(&0x18u16.to_le_bytes());
    data[at + 0x50..at + 0x52].copy_from_slice(&blocks.to_le_bytes());
    data[at + 0x54] = code;
    data[at + 0x55] = u8::from(last) << 7;
}

/// An `ISBN` record of `kind` at `at` whose area holds `area` bytes, `S = at + 0xe`.
fn record(data: &mut [u8], at: usize, kind: &[u8; 2], area: u32) {
    data[at..at + 4].copy_from_slice(b"ISBN");
    data[at + 4..at + 8].copy_from_slice(&0xeu32.to_le_bytes());
    data[at + 8..at + 10].copy_from_slice(&[2, 1]);
    data[at + 10..at + 12].copy_from_slice(kind);
    data[at + 0xe + 8..at + 0xe + 10].copy_from_slice(b"RI");
    data[at + 0xe + 10..at + 0xe + 14].copy_from_slice(&(area + 0x10).to_le_bytes());
}

fn checksum(data: &mut [u8], at: usize, len: usize) {
    let sum = data[at..at + len - 1]
        .iter()
        .fold(0u8, |s, b| s.wrapping_add(*b));
    data[at + len - 1] = 0u8.wrapping_sub(sum);
}

/// The chain shape of the 18 Maxwell corpus images and of the V100/P40 windows,
/// scaled down: a code-0 image, a `0x70` image with a `BV` record at the PCIR end,
/// then a last `0x70` image whose `RI` record is found through `u16(image + 0x16)`.
/// Returns the bytes and the flash offset the file system must land on.
fn chain(prefix: usize) -> (Vec<u8>, u32) {
    let mut data = std::vec![0u8; prefix + 0x3000];
    if prefix != 0 {
        data[0..4].copy_from_slice(b"NVGI");
        data[4..8].copy_from_slice(&((0x10u32 << 16) | (1 << 8)).to_le_bytes());
        data[0x14..0x18].copy_from_slice(&(prefix as u32).to_le_bytes());
    }
    let (a, b, c) = (prefix, prefix + 0x800, prefix + 0x1000);
    image(&mut data, a, 4, 0, false);
    image(&mut data, b, 4, 0x70, false);
    record(&mut data, b + 0x58, b"BV", 0);
    image(&mut data, c, 16, 0x70, true);
    // The RI record sits so that `S + 0x10` plus the prefix is 4 KiB aligned.
    let located = 0x2000 - prefix as u32 % 0x1000;
    let record_at = located - 0x1e;
    record(&mut data, prefix + record_at as usize, b"RI", 0x1000);
    let flash = prefix + located as usize;
    data[flash..flash + 4].copy_from_slice(b"JFFS");
    data[flash + 4..flash + 8].copy_from_slice(&2u32.to_le_bytes());
    data[flash + 8..flash + 12].copy_from_slice(&0x1000u32.to_le_bytes());
    // Put the RI image's extension at the record (the u16(image + 0x16) fallback).
    let extension = (prefix as u32 + record_at - c as u32) as u16;
    data[c + 0x16..c + 0x18].copy_from_slice(&extension.to_le_bytes());
    checksum(&mut data, a, 0x800);
    checksum(&mut data, b, 0x800);
    checksum(&mut data, c, 0x2000);
    (data, flash as u32)
}

#[test]
fn locates_through_the_descriptor_walk_in_file_and_window_views() {
    for prefix in [0x600usize, 0x800, 0xa00, 0] {
        let (data, flash) = chain(prefix);
        let list = parse_owned_gv100::<4>(&data).unwrap();
        assert_eq!(list.image_base, prefix as u32);
        let types: Vec<u8> = list.entries().iter().map(|d| d.code_type).collect();
        assert_eq!(types, [0, 0x70, 0x70]);
        // The BV image's extension is its PCIR end; the RI image's is u16(image+0x16).
        assert_eq!(list.entries()[1].extension_offset, 0x58);
        let location = locate_in_image(&data, &list).unwrap().unwrap();
        assert_eq!(location.size, 0x1000);
        // File view: the NVGI base is the image's flash offset.
        if prefix != 0 {
            assert_eq!(location.flash_offset(list.image_base), Ok(flash));
        }
        // The located area is the file system, and its own size agrees (the corpus check).
        let at = (prefix as u32 + location.offset) as usize;
        assert_eq!(&data[at..at + 4], b"JFFS");
        assert_eq!(
            u32::from_le_bytes(data[at + 8..at + 12].try_into().unwrap()),
            location.size
        );
    }
    // Window view (a PROM-window capture, no prefix): the card's 0xe208 supplies it.
    let (data, _) = chain(0);
    let location = locate_in_image(&data, &parse_owned_gv100::<4>(&data).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(location.offset, 0x2000);
    assert_eq!(location.flash_offset(ifr_prefix(0xa01)), Err(MISALIGNED));
    assert_eq!(location.flash_offset(ifr_prefix(0x1001)), Ok(0x3000));
}

#[test]
fn a_bv_only_chain_has_no_inforom() {
    let (mut data, _) = chain(0x600);
    // Turn the RI record into a second BV record: the walk ends with no location.
    let list = parse_owned_gv100::<4>(&data).unwrap();
    let rec = (list.image_base
        + list.entries()[2].relative_offset
        + list.entries()[2].extension_offset) as usize;
    data[rec + 10..rec + 12].copy_from_slice(b"BV");
    assert_eq!(locate_in_image(&data, &list), Ok(None));
}

#[test]
fn reads_outside_the_image_are_bounds_errors_not_panics() {
    let (data, _) = chain(0x600);
    let mut list = parse_owned_gv100::<4>(&data).unwrap();
    let (relative, extension) = (
        list.entries[2].relative_offset,
        list.entries[2].extension_offset,
    );
    list.entries[2].relative_offset = u32::MAX - 0x100;
    list.entries[2].extension_offset = 0;
    assert_eq!(locate_in_image(&data, &list), Err(SafetyError::Bounds));
    list.entries[2].relative_offset = relative;
    list.entries[2].extension_offset = data.len() as u32;
    assert_eq!(locate_in_image(&data, &list), Err(SafetyError::Bounds));
    list.entries[2].extension_offset = extension;
    assert!(locate_in_image(&data, &list).unwrap().is_some());
    // A size or record delta that runs off the end is also a bounds error.
    let (mut data, _) = chain(0x600);
    let list = parse_owned_gv100::<4>(&data).unwrap();
    let rec = (list.image_base
        + list.entries()[2].relative_offset
        + list.entries()[2].extension_offset) as usize;
    data[rec + 4..rec + 8].copy_from_slice(&0x1_0000u32.to_le_bytes());
    assert_eq!(locate_in_image(&data, &list), Err(SafetyError::Bounds));
}

#[test]
fn the_translation_masks_the_register_field_and_wraps() {
    let location = Location {
        record: 0,
        offset: 0x39600,
        size: 0x8000,
    };
    assert_eq!(ifr_prefix(0xa01), 0xa00);
    assert_eq!(ifr_prefix(0xa00), 0xa00);
    assert_eq!(ifr_prefix(0xff00_0a03), 0xa00);
    assert_eq!(location.flash_offset(ifr_prefix(0xa00)), Ok(0x3a000));
    assert_eq!(location.flash_offset(0), Err(MISALIGNED));
    let high = Location {
        offset: 0xffff_f600,
        ..location
    };
    assert_eq!(high.flash_offset(0xa00), Ok(0));
}

#[test]
fn pascal_mount_refuses_when_stock_e208_offset_is_misaligned() {
    let location = Location {
        record: 0x38000,
        offset: 0x39600,
        size: 0x8000,
    };
    assert_eq!(location.flash_offset(ifr_prefix(0x401)), Err(MISALIGNED));
    assert_eq!(location.flash_offset(ifr_prefix(0xa01)), Ok(0x3a000));
}

#[test]
fn a_faulted_e208_read_is_not_an_image_offset() {
    let location = Location {
        record: 0x38000,
        offset: 0x39e00,
        size: 0x8000,
    };
    // The low bits of this fault word complete the offset to a 4 KiB boundary.
    assert_eq!(
        location.flash_offset(ifr_prefix(0xbad0_0200)),
        Ok(0xd3_a000)
    );
    assert_eq!(location.flash_offset_on_card(0xbad0_0200), Err(MISALIGNED));
    assert_eq!(location.flash_offset_on_card(u32::MAX), Err(MISALIGNED));
    assert_eq!(location.flash_offset_on_card(0x201), Ok(0x3a000));
}

/// The oracle's gate cases, one gate closed at a time: the walk gates stop before any
/// BAR0 read, the device gates after the walk and before `0xe208`.
#[test]
fn each_closed_gate_matches_the_original_status_and_reads() {
    let all = PMGR | VBIOS_PATH | SPI_FLAG | SPI_DEVICE;
    let gated = |flags: u32| {
        LOCATE_CASES
            .iter()
            .find(|c| c.spec[0] == 0xa01 && c.spec[1] == flags && c.spec[3] == 0x38000)
            .unwrap()
    };
    for (closed, reads) in [(PMGR, 0), (VBIOS_PATH, 0), (SPI_FLAG, 14), (SPI_DEVICE, 14)] {
        let flags = all & !closed;
        let case = gated(flags);
        let gates = gates(flags);
        assert!(!(gates.admit_walk() && gates.admit_device()), "{closed:#x}");
        assert_eq!(gates.admit_walk(), reads != 0, "{closed:#x}");
        assert_eq!(
            (case.status, case.device, case.reads),
            (NOT_SUPPORTED, false, reads)
        );
    }
    let open = gated(all);
    assert_eq!((open.status, open.device), (0, true));
}

#[test]
fn boot1_closes_the_vbios_path_gate_only_for_field_value_one() {
    assert!(boot1_admits_vbios_path(0));
    assert!(boot1_admits_vbios_path(0x0002_0000));
    assert!(boot1_admits_vbios_path(0x0003_0000));
    assert!(boot1_admits_vbios_path(0xfffc_ffff));
    assert!(!boot1_admits_vbios_path(0x0001_0000));
    assert!(!boot1_admits_vbios_path(0xfffd_ffff));
}

#[test]
fn mount_admission_uses_stocks_lost_signal_and_refuses_pri_faults() {
    let gates = Gates {
        pmgr: true,
        vbios_path: true,
        spi_flag: true,
        spi_device: true,
    };
    let attach = 0x1320_00a1;
    // _nv049706rm: BOOT_0 differs from the attach value -> lost (all ones always differs).
    for now in [0xffff_ffff, 0xbad0_0100, 0x1340_00a1] {
        assert!(gpu_lost(now, attach), "{now:#010x}");
        assert!(
            !admits_mount(now, attach, 0x0002_0000, &gates),
            "{now:#010x}"
        );
    }
    assert!(!gpu_lost(attach, attach));
    // No cached identity: unknown, not lost (per-access reads still fail closed).
    assert!(!gpu_lost(0xffff_ffff, 0));
    // A PRI-fault or all-ones BOOT_1 leaves the gpu+0x898 inference without input.
    for boot1 in [0xffff_ffff, 0xbad1_2345] {
        assert!(
            !admits_mount(attach, attach, boot1, &gates),
            "{boot1:#010x}"
        );
    }
    assert!(admits_mount(attach, attach, 0x0002_0000, &gates));

    let closed = Gates {
        pmgr: false,
        ..gates
    };
    assert!(!admits_mount(attach, attach, 0x0002_0000, &closed));
}
