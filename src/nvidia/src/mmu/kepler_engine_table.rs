//! Kepler GK10x engine list from the `NV_PTOP_DEVICE_INFO` words at `0x22700`, and the PBDMAs
//! that serve each runlist.
//!
//! The word format is the one GV100 uses, so the chains come from
//! [`super::engine_discovery`]. What differs is the content: GK107 has an ENUM and an
//! ENGINE_TYPE word per engine and no DATA word, and numbers its copy and video engines with
//! one type each.
//!
//! Layout and types are those of 470.256.02 `nv-kernel.o_binary`: `_nv020317rm` splits the
//! words, and `_nv020449rm` returns the eight-row engine table it matches types against. The
//! installer `_nv003107rm` gives both to the Kepler chips. nouveau `nvkm/subdev/top/gk104.c`
//! agrees.
//!
//! Decoding only. Nothing here reads or writes a register.
use super::engine_discovery::{Chains, Error};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Graphics,
    Copy(u8),
    /// Video picture decode.
    Mspdec,
    /// Video post-processing.
    Msppp,
    /// Video bitstream decode.
    Msvld,
    /// Video encode.
    Msenc,
}

/// One engine. A field is `None` when the ENUM word does not mark it valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub kind: Kind,
    pub fifo_tag: Option<u8>,
    pub runlist: Option<u8>,
    pub interrupt_bit: Option<u8>,
    pub reset_bit: Option<u8>,
}

fn kind(device_type: u32) -> Result<Kind, Error> {
    Ok(match device_type {
        0 => Kind::Graphics,
        1..=3 => Kind::Copy(device_type as u8 - 1),
        8 => Kind::Mspdec,
        9 => Kind::Msppp,
        10 => Kind::Msvld,
        11 => Kind::Msenc,
        _ => return Err(Error::UnknownEngine),
    })
}

/// Engines in table order. An unknown type or an engine without both words is an error.
pub fn engines(words: &[u32; 64]) -> impl Iterator<Item = Result<Engine, Error>> + '_ {
    Chains::new(words).map(|chain| {
        let chain = chain?;
        let word = chain.enumeration.ok_or(Error::IncompleteChain)?;
        let field = |valid: u32, shift: u32, mask: u32| {
            (word & valid != 0).then_some(((word >> shift) & mask) as u8)
        };
        Ok(Engine {
            kind: kind(chain.device_type.ok_or(Error::IncompleteChain)?)?,
            fifo_tag: field(0x20, 26, 15),
            runlist: field(0x10, 21, 15),
            interrupt_bit: field(0x08, 15, 31),
            reset_bit: field(0x04, 9, 31),
        })
    })
}

/// PBDMAs on GK10x and GK110. 470.256.02 `_nv020507rm` returns this constant; it does not read
/// the count from `0x2004` as the GM20x body does.
pub const PBDMAS: usize = 3;

/// PBDMAs that serve `runlist`, in ascending order. `runlist_masks[i]` is the word at
/// `0x2390 + 4 * i`: bit `r` is set when PBDMA `i` serves runlist `r`. `_nv020317rm` tests the
/// same bit.
pub fn pbdmas_for_runlist(
    runlist_masks: &[u32; PBDMAS],
    runlist: u8,
) -> impl Iterator<Item = usize> + '_ {
    let bit = 1u32.checked_shl(u32::from(runlist)).unwrap_or(0);
    (0..PBDMAS).filter(move |&pbdma| runlist_masks[pbdma] & bit != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `0x22700..0x22740` of an NVS 510 (GK107, `10de:0ffd`, `PMC_BOOT_0` `0x0e73d0a2`), read
    /// on 2026-12-20. The other 48 words are zero.
    const NVS510: [u32; 16] = [
        0x8006183e, 0x00000003, 0x90828c3e, 0x00000007, 0x94a30e3e, 0x0000000b, 0x9c03aa3e,
        0x0000000f, 0x8428a23e, 0x00000023, 0x8840023e, 0x00000027, 0x8c679e3e, 0x0000002b,
        0x98c8243e, 0x0000002f,
    ];

    /// `0x2390`, `0x2394` and `0x2398` of the same board, read on 2026-12-23.
    const NVS510_RUNLIST_MASKS: [u32; PBDMAS] = [0x0000_0001, 0x0000_006e, 0x0000_0010];

    fn table(words: &[u32]) -> [u32; 64] {
        let mut table = [0; 64];
        table[..words.len()].copy_from_slice(words);
        table
    }

    #[test]
    fn nvs510_table_lists_eight_engines_on_seven_runlists() {
        let engine = |kind, tag, runlist, interrupt, reset| {
            Ok(Engine {
                kind,
                fifo_tag: Some(tag),
                runlist: Some(runlist),
                interrupt_bit: Some(interrupt),
                reset_bit: Some(reset),
            })
        };
        // CE2 shares the graphics runlist.
        let want = [
            engine(Kind::Graphics, 0, 0, 12, 12),
            engine(Kind::Copy(0), 4, 4, 5, 6),
            engine(Kind::Copy(1), 5, 5, 6, 7),
            engine(Kind::Copy(2), 7, 0, 7, 21),
            engine(Kind::Mspdec, 1, 1, 17, 17),
            engine(Kind::Msppp, 2, 2, 0, 1),
            engine(Kind::Msvld, 3, 3, 15, 15),
            engine(Kind::Msenc, 6, 6, 16, 18),
        ];
        let words = table(&NVS510);
        let mut got = engines(&words);
        for engine in want {
            assert_eq!(got.next(), Some(engine));
        }
        assert_eq!(got.next(), None);
    }

    #[test]
    fn unmarked_fields_are_none_and_bad_chains_are_errors() {
        let first = |words: &[u32]| engines(&table(words)).next();
        assert_eq!(
            first(&[0x90828c02, 0x00000007]),
            Some(Ok(Engine {
                kind: Kind::Copy(0),
                fifo_tag: None,
                runlist: None,
                interrupt_bit: None,
                reset_bit: None,
            }))
        );
        assert_eq!(first(&[]), None);
        // Type 4, a type word alone, an ENUM word alone, and a chain the table never ends.
        assert_eq!(
            first(&[0x8006183e, 0x00000013]),
            Some(Err(Error::UnknownEngine))
        );
        assert_eq!(first(&[0x00000003]), Some(Err(Error::IncompleteChain)));
        assert_eq!(first(&[0x0006183e]), Some(Err(Error::IncompleteChain)));
        let open = table(&[0x8006183e]);
        let mut open = engines(&open);
        assert_eq!(open.next(), Some(Err(Error::IncompleteChain)));
        assert_eq!(open.next(), None);
    }

    #[test]
    fn nvs510_serves_every_engine_runlist_from_one_pbdma() {
        // Graphics, CE0, CE1, CE2, MSPDEC, MSPPP, MSVLD, MSENC.
        let want = [0, 2, 1, 0, 1, 1, 1, 1];
        let words = table(&NVS510);
        let mut got = engines(&words);
        for pbdma in want {
            let runlist = got.next().unwrap().unwrap().runlist.unwrap();
            assert!(pbdmas_for_runlist(&NVS510_RUNLIST_MASKS, runlist).eq([pbdma]));
        }
        assert_eq!(got.next(), None);
    }

    #[test]
    fn a_runlist_can_have_several_pbdmas_or_none() {
        let masks = [0x8000_0001, 0, 0x0000_0001];
        assert!(pbdmas_for_runlist(&masks, 0).eq([0, 2]));
        assert!(pbdmas_for_runlist(&masks, 31).eq([0]));
        for runlist in [1, 32, u8::MAX] {
            assert_eq!(pbdmas_for_runlist(&masks, runlist).next(), None);
        }
    }
}
