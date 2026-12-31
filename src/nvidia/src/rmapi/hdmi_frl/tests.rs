//! CPU responses of 580.178.04 _nv025539rm to 132-byte NV0073 commands.
//! The caller can reuse a filled result. Check changes to the complete packet.
use crate::le::idx::put_u32;
use crate::rmapi::{ctrl_ext9, status};

const UHD: [u32; 14] = [
    4, 10, 118800, 4400, 3840, 10, 0, 0, 8, 192, 192, 4, 960, 16384,
];
const CMD: u32 = ctrl_ext9::CMD_DISP73_02A8;

fn command(cmd: u8, input: &[u32; 14]) -> [u8; 132] {
    let mut p = [0x5a; 132];
    p[0] = cmd;
    for (i, &v) in input.iter().enumerate() {
        put_u32(&mut p, 4 + 4 * i, v);
    }
    p
}

fn check(mut p: [u8; 132], want: [u8; 132]) {
    assert_eq!(ctrl_ext9::dispatch(CMD, &mut p), Some(status::OK));
    assert_eq!(p, want);
}

fn check_line(cmd: u8, input: &[u32; 14], flags: [u8; 5], counts: [u32; 5]) {
    let p = command(cmd, input);
    let mut want = p;
    want[60..96].fill(0);
    want[68..73].copy_from_slice(&flags);
    for (i, &v) in counts.iter().enumerate() {
        put_u32(&mut want, 76 + 4 * i, v);
    }
    check(p, want);
}

#[test]
fn uhd_120_rgb10_needs_blanking_and_can_exceed_the_meter() {
    check_line(1, &UHD, [0, 1, 1, 1, 1], [145, 0, 0, 0, 0]);
    let mut mode = UHD;
    mode[1] = 8;
    check_line(1, &mode, [0, 1, 1, 0, 0], [0; 5]);
    mode[1] = 6;
    check_line(1, &mode, [0, 1, 0, 0, 0], [0; 5]);
    mode[6] = 3; // YCbCr 4:2:0
    check_line(1, &mode, [0, 1, 1, 1, 1], [0; 5]);
}

#[test]
fn audio_and_video_transport_can_differ() {
    let mode = [
        4, 12, 59400, 3856, 3840, 8, 0, 0, 8, 192, 192, 4, 960, 16384,
    ];
    check_line(1, &mode, [0, 0, 1, 1, 1], [0; 5]);
    check_line(2, &mode, [1; 5], [0, 5760, 1920, 96, 48]);
    let mode = [3, 6, 59400, 4400, 3840, 12, 2, 0, 2, 48, 192, 4, 960, 16384];
    check_line(1, &mode, [0, 1, 1, 1, 1], [0; 5]);
}

#[test]
fn dsc_chunk_limit_and_aligned_blanking() {
    let mut input = UHD;
    input[13] = 5759;
    check_line(2, &input, [0; 5], [0; 5]);
    input[13] = 5760;
    check_line(2, &input, [1; 5], [0, 5760, 1920, 280, 128]);
    let mode = [
        4, 12, 237600, 8800, 7680, 12, 0, 0, 8, 192, 160, 8, 960, 16384,
    ];
    check_line(1, &mode, [0, 1, 0, 0, 0], [0; 5]);
    check_line(2, &mode, [1; 5], [0, 9600, 3200, 464, 127]);
}

#[test]
fn precomputed_vic_uses_packing_and_depth_and_only_writes_the_requested_fields() {
    for (cmd, vic, packing, depth, rate, target) in [
        (3, 118, 0, 10, 1, 0),
        (3, 16, 0, 10, 0, 0),
        (4, 118, 0, 10, 5, 0),
        (4, 118, 1, 12, 6, 0),
        (4, 118, 2, 12, 4, 0),
        (4, 118, 3, 10, 3, 0),
        (5, 118, 0, 10, 2, 192),
        (5, 118, 3, 10, 1, 113),
        (5, 219, 3, 10, 1, 106),
    ] {
        let mut p = command(cmd, &UHD);
        put_u32(&mut p, 96, vic);
        put_u32(&mut p, 100, packing);
        put_u32(&mut p, 104, depth);
        let mut want = p;
        if cmd == 3 {
            want[116] = rate as u8;
        } else {
            put_u32(&mut want, 108, rate);
            if cmd == 5 {
                put_u32(&mut want, 112, target);
            }
        }
        check(p, want);
    }
    for cmd in [4, 5] {
        let mut p = command(cmd, &UHD);
        put_u32(&mut p, 96, 16);
        check(p, p);
    }
}

#[test]
fn dsc_geometry_is_written_even_on_a_width_rejection() {
    for (packing, max_count, max_width, count, width, ok) in [
        (0, 8, 960, 4, 960, 1),
        (0, 8, 959, 4, 960, 0),
        (0, 2, 2720, 0, 0, 0),
        (2, 8, 1920, 2, 1920, 1),
        (3, 8, 1920, 2, 1920, 1),
    ] {
        let mut p = command(6, &UHD);
        put_u32(&mut p, 28, packing);
        put_u32(&mut p, 120, max_count);
        put_u32(&mut p, 124, max_width);
        let mut want = p;
        put_u32(&mut want, 48, count);
        put_u32(&mut want, 52, width);
        want[128] = ok;
        check(p, want);
    }
}

#[test]
fn rejected_inputs_leave_the_packet_alone() {
    let mut p = command(7, &UHD);
    let original = p;
    assert_eq!(
        ctrl_ext9::dispatch(CMD, &mut p),
        Some(status::INVALID_ARGUMENT)
    );
    assert_eq!(
        ctrl_ext9::dispatch(CMD, &mut p[..131]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(p, original);
}

#[test]
fn no_pixel_clock_or_line_time_cannot_pass_metering() {
    for (index, audio) in [(2, 1), (3, 0)] {
        let mut mode = UHD;
        mode[index] = 0;
        check_line(2, &mode, [0, audio, 0, 0, 0], [0; 5]);
    }
}
