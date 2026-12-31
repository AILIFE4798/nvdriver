//! The statuses asserted here are stock 580.178.04 CPU-RM's for the same wire input, checked against
//! the closed binary (`nv-kernel.o_binary`: `_nv000342rm` `GspMsgQueueReceiveStatus`, `_nv000343rm`
//! `GspMsgQueueSendCommand`, `_nv013989rm` `_kgspRpcSendMessage`, `_nv013893rm` `_issueRpcLarge`,
//! `_nv013982rm` `_kgspRpcDrainOneEvent`) and the open-gpu-kernel-modules 580.178.04 sources
//! (`src/nvidia/src/kernel/gpu/gsp/...`, `src/nvidia/src/kernel/vgpu/rpc.c`). What the model does
//! not cover is listed in docs/OFFLINE_TESTING.md.

use super::*;
use crate::gpu::gsp_rpc::{
    event, func, message_checksum, unpack_message, ContinuationSplitter, Error,
    MSG_ELEM_HEADER_BYTES, RPC_HEADER_BYTES,
};
use crate::gpu::gsp_transport::{
    recv_rpc, recv_rpc_reassembled, send_rpc, send_rpc_fragmented, wait_for_rm_init_done,
    RingIndices, GSP_CMDQ_SPACE_TIMEOUT_US, GSP_MSGQ_READ_ATTEMPTS,
};

fn legacy_rpc(function: u32, seq: u32, payload: &[u8]) -> RpcHeader {
    RpcHeader {
        rpc_result: 0,
        rpc_result_private: 0,
        ..RpcHeader::request(function, payload.len() as u32, seq, 0)
    }
}

#[test]
fn legacy_ring_send_recv_wraps_and_validates_checksum_and_sequence() {
    const PAGES: u32 = 8;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    for i in 0..40u32 {
        let payload = vec![i as u8; [16usize, 5000][(i % 2) as usize]];
        let seq = send_rpc(
            &mut gsp,
            &mut idx,
            0,
            &mut cmdq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            &payload,
            0,
        )
        .unwrap();
        gsp.process(&cmdq);
        gsp.cmd_tail = gsp.cmd_head;
        gsp.reply(
            &mut msgq,
            &legacy_rpc(func::GSP_RM_CONTROL, seq, &payload),
            &payload,
        );
        let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
            .unwrap()
            .unwrap();
        let rseq = received.seq;
        let rpc = received.rpc;
        let len = received.declared_payload_len;
        assert_eq!((rseq, rpc.sequence, len), (seq, seq, payload.len()));
        assert_eq!(received.payload.len(), payload.len());
        assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
            .unwrap()
            .is_none());
    }
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    assert_eq!(gsp.requests.len(), 40);
    assert_eq!(gsp.msg_tail, gsp.msg_head);
}

/// One payload byte flipped: the element and RPC headers stay valid, so only the XOR checksum over
/// +0x00..total catches it. Stock `GspMsgQueueReceiveStatus` reads the element three times
/// (`nMaxRetries = 3`, message_queue_cpu.c:615), fails with `NV_ERR_INVALID_DATA` (`0x25`, :685-688),
/// and still marks the element consumed and advances its receive counter (:734, :772-782).
#[test]
fn legacy_ring_bad_checksum_is_read_three_times_then_consumed() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let mut frame = vec![0u8; MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[1; 16]);
    let (total, _) = pack_message(&mut frame, 0, &rpc, &[1; 16]).unwrap();
    frame[MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES] ^= 0x10; // first payload byte, +0x50
    assert_eq!(
        unpack_message(&frame[..total]).unwrap_err(),
        Error::BadChecksum
    );
    gsp.write_raw(&mut msgq, &frame[..total]);
    gsp.msg_seq = 1;
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));
    assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .is_none());
    // The next element is numbered after the bad one and is received.
    gsp.reply(&mut msgq, &rpc, &[1; 16]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    let len = received.declared_payload_len;
    assert_eq!((seq, len, idx.rx_seq), (1, 16, 2));

    // A bad read that the next read no longer sees (the data was still in flight) succeeds on the
    // second read.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let good = frame[MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES] ^ 0x10;
    gsp.write_raw(&mut msgq, &frame[..total]);
    gsp.repair_on_refresh = Some((2, MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES, good));
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    let len = received.declared_payload_len;
    assert_eq!((seq, len, gsp.refreshes), (0, 16, 2));
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));
}

/// Stock's receive-side `seqNum` check (message_queue_cpu.c:693-717): an element that is not the
/// next one is read three times and fails like a bad checksum, consumed; an older element that brings
/// the reads closer to the receive counter is skipped and earns one more read.
#[test]
fn legacy_ring_recv_checks_element_sequence() {
    const PAGES: u32 = 8;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[2; 8]);

    // An element from the future: refused with 0x25, consumed, and the counter still advances.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply_numbered(&mut msgq, 5, &rpc, &[2; 8]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));

    // A stale copy of an element already received sits before the next one: it is skipped and the
    // next element is returned.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply(&mut msgq, &rpc, &[2; 8]);
    recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    gsp.reply_numbered(&mut msgq, 0, &rpc, &[2; 8]);
    gsp.reply(&mut msgq, &rpc, &[2; 8]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    assert_eq!((seq, idx.rx_seq), (1, 2));
    assert_eq!(gsp.msg_tail, gsp.msg_head);

    // Only stale elements: each one that converges is skipped and earns a read; when the queue runs
    // dry the receive reports an empty queue and the counter stays.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    idx.rx_seq = 4;
    gsp.reply_numbered(&mut msgq, 1, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 2, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 3, &rpc, &[2; 8]);
    assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .is_none());
    assert_eq!((gsp.msg_tail, idx.rx_seq), (3, 4));

    // A stale element that does not bring the reads closer is not skipped: three reads in all and
    // it is consumed by the failure.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    idx.rx_seq = 4;
    gsp.reply_numbered(&mut msgq, 3, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 1, &rpc, &[2; 8]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, 1 + GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (2, 5));
}

/// Rewrites the element's checksum so the XOR over its first `covered` bytes (whole 8-byte words) is
/// zero again after a header field was changed.
fn reseal(frame: &mut [u8], covered: usize) {
    crate::le::idx::zero(&mut frame[0x20..0x24]);
    let sum = message_checksum(&frame[..covered.div_ceil(8) * 8]);
    crate::le::idx::put_u32(frame, 0x20, sum);
}

#[test]
fn legacy_reply_assembly_does_not_complete_from_residual_staging_bytes() {
    use crate::le::idx;
    const PAGES: u32 = 8;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];

    // The previous two-page element leaves a known suffix in scratch's second page.
    let mut previous = vec![0x11; 0x1000 - RPC_HEADER_BYTES];
    let residual = [0xA7; 48];
    idx::copy(&mut previous[0x1000 - RPC_HEADER_BYTES - 48..], &residual);
    let prev_rpc = legacy_rpc(0x1003, 10, &previous);
    gsp.reply_numbered(&mut msgq, 0, &prev_rpc, &previous);

    // This one-page element declares 4064 payload bytes; only 4016 came from this element.
    let mut payload = vec![0x55; 0x1000 - RPC_HEADER_BYTES];
    idx::copy(&mut payload[0x1000 - RPC_HEADER_BYTES - 48..], &residual);
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 10, &payload);
    let mut frame = vec![0u8; 2 * MSG_PAGE_BYTES];
    let (total, _) = pack_message(&mut frame, 1, &rpc, &payload).unwrap();
    idx::put_u32(&mut frame, 0x28, 1);
    reseal(&mut frame, total);
    gsp.write_raw(&mut msgq, &frame[..MSG_PAGE_BYTES]);
    // A later continuation has exactly the 48 bytes needed to make the bounded slice appear complete
    // if the assembler forgets that those bytes belong after the primary's declared span.
    let continuation = RpcHeader::continuation(48, 11);
    gsp.reply_numbered(&mut msgq, 2, &continuation, &[0xCC; 48]);

    let mut out = vec![0xEE; payload.len()];
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            10,
            &mut out,
        ),
        Err(NvStatus(0x65))
    );
    assert!(out[..0x1000 - 0x50].iter().all(|&byte| byte == 0x55));
    assert!(out[0x1000 - 0x50..].iter().all(|&byte| byte == 0xEE));
    assert_eq!((gsp.msg_tail, idx.rx_seq), (4, 3));
}

#[test]
fn legacy_reassembled_reply_completes_on_receive_64() {
    const PAGES: u32 = 128;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let first = RpcHeader {
        rpc_result: 0,
        rpc_result_private: 0,
        ..RpcHeader::request(func::GSP_RM_CONTROL, 1, 50, 0)
    };
    gsp.reply(&mut msgq, &first, b"A");
    for i in 1..64u32 {
        let cont = RpcHeader::continuation(1, 50 + i);
        gsp.reply(&mut msgq, &cont, b"x");
    }
    let mut out = [0u8; 64];
    let result = recv_rpc_reassembled(
        &mut gsp,
        &mut idx,
        0,
        &mut msgq,
        &mut scratch,
        func::GSP_RM_CONTROL,
        50,
        &mut out,
    );
    assert_eq!(result, Ok((NvStatus(0), 64)));
    assert_eq!(out[0], b'A');
    assert!(out[1..].iter().all(|&byte| byte == b'x'));
}

#[test]
fn legacy_reassembled_incomplete_reply_times_out_after_64_receives() {
    const PAGES: u32 = 128;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let first = RpcHeader::request(func::GSP_RM_CONTROL, 1, 70, 0);
    gsp.reply(&mut msgq, &first, b"A");
    for i in 1..64u32 {
        let cont = RpcHeader::continuation(1, 70 + i);
        gsp.reply(&mut msgq, &cont, b"x");
    }
    let mut out = [0u8; 65];
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            70,
            &mut out,
        ),
        Err(NvStatus(0x65))
    );
    assert_eq!(gsp.msg_tail, gsp.msg_head);
}

/// A failed consumer-index write is not returned as itself. Stock logs a failed `msgqRxMarkConsumed`
/// of a skipped older element and reads on (`0x619a283` -> `0x619a33d` -> `0x619a289`), and returns
/// `0xffff` without advancing the receive sequence when the final one fails (`0x619a140` ->
/// `0x619a320`).
#[test]
fn legacy_ring_consume_failure_is_generic_and_keeps_the_sequence() {
    const PAGES: u32 = 8;
    const IO_FAILURE: NvStatus = NvStatus(0x62);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[2; 8]);

    // The element is the expected one; only the final consume fails.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply(&mut msgq, &rpc, &[2; 8]);
    gsp.fail_msgq_tail_write = Some(IO_FAILURE);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0xffff)
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (0, 0));

    // An older element whose skip cannot be recorded: the reads go on, and the receive ends at the
    // final consume, not at the failed skip.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    idx.rx_seq = 1;
    gsp.reply_numbered(&mut msgq, 0, &rpc, &[2; 8]);
    gsp.fail_msgq_tail_write = Some(IO_FAILURE);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0xffff)
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (0, 1));
    assert_eq!(gsp.refreshes, GSP_MSGQ_READ_ATTEMPTS + 1);
}

/// An element whose `elemCount` (+0x28) is past the pages queued: each of stock's three reads stops at
/// the first missing page with `NV_ERR_NOT_READY` (`0x55`, message_queue_cpu.c:636-645), and
/// `msgqRxMarkConsumed` (`_nv046460rm`) then looks at the producer index once more. If the pages are
/// still missing it consumes nothing, the receive counter stays and the receive fails with
/// `NV_ERR_GENERIC` (`0xffff`, :772-778); if they arrived it consumes them unchecked, advances the counter
/// and returns the `0x55` (:779-782). Pages that arrive during the reads are read normally.
#[test]
fn legacy_ring_element_count_past_queued_pages() {
    const PAGES: u32 = 8;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    let mut frame = vec![0u8; 4 * MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[3; 16]);
    let (total, _) = pack_message(&mut frame, 0, &rpc, &[3; 16]).unwrap();
    crate::le::idx::put_u32(&mut frame, 0x28, 3);

    // The pages never come: 0xffff, nothing consumed, and the next receive sees the same element.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &frame[..total]);
    for _ in 0..2 {
        assert_eq!(
            recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
            NvStatus(0xffff)
        );
        assert_eq!((gsp.msg_tail, idx.rx_seq), (0, 0));
    }
    // One look at the start, one per read, one more before marking it consumed.
    assert_eq!(gsp.head_reads, 2 * (1 + GSP_MSGQ_READ_ATTEMPTS + 1));
    assert_eq!(gsp.refreshes, 2 * GSP_MSGQ_READ_ATTEMPTS);

    // The pages arrive after the third read: consumed unchecked, the counter advances, 0x55.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &frame[..3 * MSG_PAGE_BYTES]);
    gsp.msg_head = 1;
    gsp.late_head = Some((1 + GSP_MSGQ_READ_ATTEMPTS + 1, 3));
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x55)
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (3, 1));

    // Once the delayed head publishes page 3, a later reply advances beyond it and remains visible.
    let later = legacy_rpc(func::GSP_RM_CONTROL, 1, &[9; 8]);
    gsp.reply_numbered(&mut msgq, 1, &later, &[9; 8]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    assert_eq!(
        (received.seq, gsp.msg_head, gsp.msg_tail, idx.rx_seq),
        (1, 4, 4, 2)
    );

    // A three-page reply whose last two pages arrive during the second read is received.
    let payload: Vec<u8> = (0..9000u32).map(|i| i as u8).collect();
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &payload);
    let (total, pages) = pack_message(&mut frame, 0, &rpc, &payload).unwrap();
    assert_eq!(pages, 3);
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &frame[..total]);
    gsp.msg_head = 1;
    gsp.late_head = Some((3, 3));
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    let len = received.declared_payload_len;
    assert_eq!((seq, len, gsp.msg_tail, idx.rx_seq), (0, 9000, 3, 1));
    // Two reads, the second pulling the ring in again once the new pages are queued.
    assert_eq!(gsp.refreshes, 3);
}

/// An element whose `elemCount` is 0: stock copies the first page only, checks it as usual, and marks
/// zero pages consumed (`_nv046460rm` rewrites the same read pointer) while still advancing its receive
/// counter (message_queue_cpu.c:772-782). The element stays at the head of the queue: the next receive
/// reads it again as an older element, skips it once without moving (`nMaxRetries++`, :702-714), and
/// fails after four reads with `NV_ERR_INVALID_DATA`, the counter advancing each time.
#[test]
fn legacy_ring_element_count_zero_is_never_consumed() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let mut frame = vec![0u8; MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[4; 16]);
    let (total, _) = pack_message(&mut frame, 0, &rpc, &[4; 16]).unwrap();
    crate::le::idx::put_u32(&mut frame, 0x28, 0);
    reseal(&mut frame, total);
    gsp.write_raw(&mut msgq, &frame[..total]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    let got = received.rpc;
    let len = received.declared_payload_len;
    assert_eq!((seq, got.function, len), (0, func::GSP_RM_CONTROL, 16));
    assert_eq!((gsp.msg_tail, idx.rx_seq), (0, 1));
    for rx_seq in 2..4 {
        let refreshes = gsp.refreshes;
        assert_eq!(
            recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
            NvStatus(0x25)
        );
        assert_eq!(gsp.refreshes - refreshes, GSP_MSGQ_READ_ATTEMPTS + 1);
        assert_eq!((gsp.msg_tail, idx.rx_seq), (0, rx_seq));
    }
}

/// Stock's status queue does not look at the RPC header's version or signature (message_queue_cpu.c:608-785,
/// `_kgspRpcDrainOneEvent` kernel_gsp.c:1808-1820): a reply carrying other values is received like any other.
#[test]
fn legacy_ring_recv_ignores_rpc_version_and_signature() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let rpc = RpcHeader {
        header_version: 0x0200_0000,
        signature: 0x1234_5678,
        ..legacy_rpc(func::GSP_RM_CONTROL, 0, &[5; 8])
    };
    gsp.reply(&mut msgq, &rpc, &[5; 8]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let seq = received.seq;
    let got = received.rpc;
    let len = received.declared_payload_len;
    assert_eq!((seq, got, len), (0, rpc, 8));
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));
}

/// `rpc.length` outside `0x20..=0xffd0`: stock's checksum covers `0x30 + rpc.length` bytes taken modulo
/// 2^32 (`_nv000342rm` `0x619a18b`), then the sequence is checked, and only then the length
/// (`0x619a127`-`0x619a132`), which fails with `NV_ERR_INVALID_PARAM_STRUCT` (`0x3a`, message_queue_cpu.c:761-770)
/// after one read; the element is consumed and the counter advances (:772-782). The checksum reads the
/// staging area, not the element's pages, so a length past the element covers what an earlier message left
/// there. A checksum that would cover bytes past `scratch` (or past stock's 64 KiB staging area) cannot be
/// reproduced; master refuses it with `0x2f` and leaves the element queued.
#[test]
fn legacy_ring_rpc_length_out_of_range() {
    const PAGES: u32 = 4;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let mut frame = vec![0u8; 2 * MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[6; 16]);
    let (total, _) = pack_message(&mut frame, 0, &rpc, &[6; 16]).unwrap();
    let with_length = |length: u32| {
        let mut f = frame.clone();
        crate::le::idx::put_u32(&mut f, MSG_ELEM_HEADER_BYTES + 8, length);
        f
    };

    // Too short, checksum and sequence good: one read, 0x3a, consumed.
    let mut short = with_length(0x10);
    reseal(&mut short, MSG_ELEM_HEADER_BYTES + 0x10);
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &short[..total]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x3a)
    );
    assert_eq!((gsp.refreshes, gsp.msg_tail, idx.rx_seq), (1, 1, 1));

    // 0xfffffff0: the checksum covers (0x30 + length) mod 2^32 = 0x20 bytes, all zero in the element
    // header, so it passes whatever the stored checksum is; then 0x3a.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &with_length(0xffff_fff0)[..total]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x3a)
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));

    // Too short with a bad checksum fails the checksum first: three reads, 0x25.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.write_raw(&mut msgq, &with_length(0x10)[..total]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!((gsp.refreshes, gsp.msg_tail, idx.rx_seq), (3, 1, 1));

    // In range but past the one-page element: the checksum and payload take the second staging page
    // as it is (here zero), and the element is received.
    let mut long = with_length(0x1800);
    reseal(&mut long, MSG_ELEM_HEADER_BYTES + 0x1800);
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    crate::le::idx::zero(&mut scratch);
    gsp.write_raw(&mut msgq, &long[..total]);
    let received = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    let got = received.rpc;
    let len = received.declared_payload_len;
    assert_eq!((got.length, len), (0x1800, 0x1800 - RPC_HEADER_BYTES));
    assert_eq!(
        received.payload.len(),
        MSG_PAGE_BYTES - MSG_ELEM_HEADER_BYTES - RPC_HEADER_BYTES
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));

    // Past the scratch buffer (and past stock's staging area): refused with 0x2f, left queued.
    for length in [0x3000, 0xffe0] {
        let mut gsp = LegacyGsp::new(PAGES);
        let mut idx = RingIndices::new(PAGES);
        gsp.write_raw(&mut msgq, &with_length(length)[..total]);
        assert_eq!(
            recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
            NvStatus(0x2f)
        );
        assert_eq!((gsp.msg_tail, idx.rx_seq), (0, 0));
    }
}

/// A full command ring: stock `GspMsgQueueSendCommand` waits up to 1 s for each element's space
/// (`_nv000343rm`, message_queue_cpu.c:522-547), then fails with `NV_ERR_BUSY_RETRY` (`0x03`,
/// :549-556) without publishing. Its queue counter (`txSeqNum`, the element's `seqNum`) advances only
/// on success (:588), but the RPC header's sequence was taken before the queue was tried
/// (kernel_gsp.c:405), so the next request goes out with the next element number and a skipped RPC
/// sequence. `_issueRpcLarge` hands its caller `NV_ERR_GENERIC` instead (rpc.c:2081, :2118).
#[test]
fn legacy_ring_full_waits_then_returns_busy_retry() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    let mut send = |gsp: &mut LegacyGsp, idx: &mut RingIndices, cmdq: &mut [u8]| {
        send_rpc(gsp, idx, 0, cmdq, &mut scratch, func::NOP, &[0; 8], 0)
    };
    for _ in 0..3 {
        send(&mut gsp, &mut idx, &mut cmdq).unwrap();
    }
    assert_eq!(
        send(&mut gsp, &mut idx, &mut cmdq).unwrap_err(),
        NvStatus(0x03)
    );
    assert_eq!(gsp.elapsed_us, u64::from(GSP_CMDQ_SPACE_TIMEOUT_US));
    assert_eq!((idx.next_seq, idx.tx_seq, idx.tx_head), (4, 3, 3));
    assert_eq!(gsp.cmd_head, 3);

    // GSP frees the ring half a second into the next wait: the send goes through, as the fourth
    // element (`seqNum` 3) carrying RPC sequence 4.
    gsp.drain_cmdq_at_us = Some(gsp.elapsed_us + 500_000);
    assert_eq!(send(&mut gsp, &mut idx, &mut cmdq).unwrap(), 4);
    assert_eq!(gsp.elapsed_us, 1_500_000);
    gsp.process(&cmdq);
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    let seqs: Vec<(u32, u32)> = gsp
        .requests
        .iter()
        .map(|r| (r.seq_num, r.sequence))
        .collect();
    assert_eq!(seqs, [(3, 4)]);
    assert_eq!((idx.next_seq, idx.tx_seq), (5, 4));

    // The fragmented send reports the full ring as NV_ERR_GENERIC.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    gsp.cmd_tail = 2; // one page free: the primary fits, the first continuation does not
    let payload = vec![7u8; 9000];
    assert_eq!(
        send_rpc_fragmented(
            &mut gsp,
            &mut idx,
            0,
            &mut cmdq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            &payload,
            0,
            RPC_HEADER_BYTES + 3000,
        )
        .unwrap_err(),
        NvStatus(0xffff)
    );
    assert_eq!((idx.next_seq, idx.tx_seq), (2, 1));
    assert_eq!(gsp.elapsed_us, u64::from(GSP_CMDQ_SPACE_TIMEOUT_US));
}

#[test]
fn legacy_fragmented_send_and_reassembled_reply_with_faults() {
    const PAGES: u32 = 16;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    let payload: Vec<u8> = (0..9000u32).map(|i| i as u8).collect();
    let max_rpc = RPC_HEADER_BYTES + 3000;
    let (start, packets) = send_rpc_fragmented(
        &mut gsp,
        &mut idx,
        0,
        &mut cmdq,
        &mut scratch,
        func::GSP_RM_CONTROL,
        &payload,
        0,
        max_rpc,
    )
    .unwrap();
    assert_eq!((start, packets), (0, 3));
    gsp.cmd_head = idx.tx_head;
    gsp.process(&cmdq);
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    let seen: Vec<u32> = gsp.requests.iter().map(|r| r.function).collect();
    assert_eq!(
        seen,
        [
            func::GSP_RM_CONTROL,
            func::CONTINUATION_RECORD,
            func::CONTINUATION_RECORD
        ]
    );

    // Reply split into primary + continuation records, reassembled by the driver.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut splitter =
        ContinuationSplitter::new(func::GSP_RM_CONTROL, &payload, 100, 0, max_rpc).unwrap();
    let mut reply_pages = Vec::new();
    while let Some((hdr, chunk)) = splitter.next_chunk() {
        let hdr = RpcHeader {
            rpc_result: 0,
            rpc_result_private: 0,
            ..hdr
        };
        reply_pages.push((hdr, chunk.to_vec()));
    }
    for (hdr, chunk) in &reply_pages {
        gsp.reply(&mut msgq, hdr, chunk);
    }
    let mut out = vec![0u8; payload.len()];
    let (status, got) = recv_rpc_reassembled(
        &mut gsp,
        &mut idx,
        0,
        &mut msgq,
        &mut scratch,
        func::GSP_RM_CONTROL,
        100,
        &mut out,
    )
    .unwrap();
    assert_eq!((status, got), (NvStatus(0), payload.len()));
    assert_eq!(out, payload);

    // Skipped continuation sequence: the first CONTINUATION_RECORD's RPC header sequence is
    // skipped; the elements' own seq_num stay consecutive. Stock _issueRpcLarge waits for
    // CONTINUATION_RECORD at the next sequence (rpc.c:2164-2171); a record with another RPC sequence
    // does not match (kernel_gsp.c:1814-1815), is logged as an unexpected event and dropped
    // (:1648-1658), and so is the record after it; the wait ends in NV_ERR_TIMEOUT (0x65,
    // :2473-2477) with every element consumed.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    for (i, (hdr, chunk)) in reply_pages.iter().enumerate() {
        let hdr = RpcHeader {
            sequence: if i == 1 {
                hdr.sequence + 5
            } else {
                hdr.sequence
            },
            ..*hdr
        };
        gsp.reply(&mut msgq, &hdr, chunk);
    }
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            100,
            &mut out
        )
        .unwrap_err(),
        NV_ERR_TIMEOUT
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (gsp.msg_head, 3));

    // Reply cut short after the primary: timeout. Same status as stock, whose wait for the next
    // CONTINUATION_RECORD times out with NV_ERR_TIMEOUT (rpc.c:2171-2187, kernel_gsp.c:2473-2477);
    // master's recv_rpc_reassembled returns it as soon as the ring is empty.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply(&mut msgq, &reply_pages[0].0, &reply_pages[0].1);
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            100,
            &mut out
        )
        .unwrap_err(),
        NV_ERR_TIMEOUT
    );
}

/// Same statuses as stock: `kgspWaitForRmInitDone_IMPL` fails with `rpcRecvPoll`'s
/// `NV_ERR_TIMEOUT` when `GSP_INIT_DONE` never comes, and otherwise returns the event's
/// `rpc_result` (kernel_gsp.c:5266-5273). `0x57` is an arbitrary non-zero result.
#[test]
fn legacy_init_done_wait_times_out_and_reports_failure() {
    const PAGES: u32 = 4;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    assert_eq!(
        wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap_err(),
        NV_ERR_TIMEOUT
    );

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let hdr = legacy_rpc(event::GSP_INIT_DONE, 0, &[0; 8]);
    gsp.reply(&mut msgq, &hdr, &[0; 8]);
    wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap();

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let hdr = RpcHeader {
        rpc_result: 0x57,
        ..legacy_rpc(event::GSP_INIT_DONE, 0, &[0; 8])
    };
    gsp.reply(&mut msgq, &hdr, &[0; 8]);
    assert_eq!(
        wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap_err(),
        NvStatus(0x57)
    );
}
