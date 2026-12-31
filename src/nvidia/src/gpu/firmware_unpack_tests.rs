//! Hand-built raw DEFLATE streams (one dynamic block that decodes to "A" or
//! nothing). Each verdict was checked with CPython `zlib.decompressobj(-15)`,
//! which applies the `inflate_table` rule `Table::build` follows.
extern crate std;

use super::{unpack, Header, Kind, Limits, Workspace};
use std::boxed::Box;

fn run(stream: &[u8], decoded_size: u32) -> Result<std::vec::Vec<u8>, Kind> {
    let mut workspace = Box::new(Workspace::new());
    let mut output = std::vec![0u8; 16];
    let decoded = unpack(
        Header {
            decoded_size,
            flags: 1,
        },
        stream,
        &mut output,
        &mut workspace,
        Limits {
            max_output: 16,
            max_blocks: 4,
            max_symbols: 64,
        },
    )
    .map_err(|failure| failure.kind)?;
    Ok(output[..decoded.bytes()].to_vec())
}

#[test]
fn complete_and_permitted_code_sets_decode() {
    // Literal 'A' and end-of-block, one bit each; the distance set is a single
    // one-bit code, which zlib permits for distances.
    let single = [
        0x05, 0xc0, 0x81, 0, 0, 0, 0, 0, 0x90, 0x36, 0xff, 0x53, 0x08,
    ];
    assert_eq!(run(&single, 1), Ok(b"A".to_vec()));
    // No distance codes at all (an empty set) is also accepted.
    let empty = [
        0x05, 0xc0, 0x81, 0x08, 0, 0, 0, 0, 0x20, 0xb6, 0xfd, 0xa5, 0x4e,
    ];
    assert_eq!(run(&empty, 1), Ok(b"A".to_vec()));
}

#[test]
fn incomplete_distance_set_is_rejected() {
    // zlib: "invalid distances set". One distance code of length 2.
    let one = [
        0x05, 0xc0, 0x81, 0, 0, 0, 0, 0x80, 0x20, 0xb6, 0xfc, 0xa5, 0x5a,
    ];
    assert_eq!(run(&one, 1), Err(Kind::InvalidTree));
    // Two distance codes of length 2: half the code space.
    let two = [
        0x05, 0xc1, 0x81, 0, 0, 0, 0, 0x80, 0x20, 0xb6, 0xfc, 0xa5, 0x7a, 0x01,
    ];
    assert_eq!(run(&two, 1), Err(Kind::InvalidTree));
}

#[test]
fn incomplete_literal_length_set_is_rejected() {
    // zlib: "invalid literal/lengths set". 'A' has length 1, end-of-block
    // length 2: three quarters of the code space.
    let stream = [
        0x05, 0xc0, 0x81, 0, 0, 0, 0, 0x80, 0x20, 0xb6, 0xfc, 0xa5, 0x4e,
    ];
    assert_eq!(run(&stream, 1), Err(Kind::InvalidTree));
}

#[test]
fn incomplete_code_length_set_is_rejected() {
    // zlib: "invalid code lengths set". The code-length code has two codes of
    // length 2 (symbols 1 and 18); the sets it describes are valid.
    let stream = [
        0x05, 0xc0, 0x01, 0x01, 0, 0, 0, 0, 0x20, 0x6d, 0xf8, 0x37, 0x05, 0x02,
    ];
    assert_eq!(run(&stream, 1), Err(Kind::InvalidTree));
}

#[test]
fn single_end_of_block_literal_code_is_accepted() {
    // A literal/length set of one one-bit code (end-of-block only), as zlib
    // permits. The block decodes to nothing, so a one-byte header mismatches.
    let stream = [0x05, 0xc0, 0x81, 0, 0, 0, 0, 0, 0x90, 0xff, 0x6b, 0x00];
    assert_eq!(run(&stream, 1), Err(Kind::SizeMismatch));
}
