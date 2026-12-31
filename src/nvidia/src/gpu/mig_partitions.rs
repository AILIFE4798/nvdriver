//! MIG GPU instance profile memory sizing (`NV2080_CTRL_CMD_GPU_DESCRIBE_PARTITIONS`, `0x2080_0185`).
//!
//! In stock 580.178.04 (`kernel_mig_manager.c`, `kern_mem_sys.c`, `kern_mem_sys_gh100.c`,
//! `kern_mem_sys_ga100.c`, `mem_mgr.c`), `subdeviceCtrlCmdGpuDescribePartitions_IMPL` runs on
//! CPU-RM:
//! 1. CPU-RM informs Physical RM (GSP-RM) of the partitionable FB layout via
//!    `NV2080_CTRL_CMD_INTERNAL_MEMSYS_SET_PARTITIONABLE_MEM` (`0x2080_0a51`, 40 B), which
//!    initializes Physical RM's AMAPLIB context and returns the aligned partitionable range
//!    `[partitionableStartAddr, partitionableEndAddr]`.
//! 2. CPU-RM queries `NV2080_CTRL_CMD_GPU_GET_VMMU_SEGMENT_SIZE` (`0x2080_017e`, 8 B).
//! 3. On Hopper and Blackwell (`GH100` / `GB100` / `GB20x`), CPU-RM queries
//!    `NV2080_CTRL_CMD_INTERNAL_STATIC_KMIGMGR_GET_SWIZZ_ID_FB_MEM_PAGE_RANGES` (`0x2080_0a66`,
//!    240 B = `15 × { u64 lo, u64 hi }`). Each non-empty (`lo <= hi`) swizzId spans
//!    `(hi - lo + 1) * vmmuSegmentSize` bytes; empty ranges (`lo > hi`, e.g. `NV_RANGE_EMPTY`)
//!    indicate HW-rejected swizzIds (`0` bytes).
//! 4. On Ampere (`GA100`), where `0x2080_0a66` returns `NV_ERR_NOT_SUPPORTED` (`0x56`), CPU-RM
//!    aligns the partitionable FB range to `vmmuSegmentSize` and computes
//!    `((totalVmmuSegments - numBoundaries) / divFactor) * vmmuSegmentSize` for
//!    `(numBoundaries, divFactor)` in `(0, 1), (1, 2), (3, 4), (7, 8)`.
//! 5. `kmigmgrDescribeGPUInstances_IMPL` maps `partitionFlag & 0x3` (`FULL=0`, `HALF=1`,
//!    `QUARTER=2`, `EIGHTH=3`) to representative swizzIds `[0, 1, 3, 7]` and fills each
//!    descriptor's `memorySize` (`+56` within the 64-byte `NV2080_CTRL_GPU_DESCRIBE_PARTITIONS_INFO`).
//!
//! When `gsp_route` forwards `0x2080_0185` directly to GSP-RM, GSP-RM populates the profile
//! flags and engine counts but leaves `memorySize == 0` because `kmemsysPopulateMIGGPUInstanceMemConfig`
//! runs on CPU-RM. This module encodes the stock queries and patches zero `memorySize` fields.

use crate::le;

/// `NV2080_CTRL_CMD_GPU_GET_VMMU_SEGMENT_SIZE` (`ctrl2080gpu.h`, 8 B).
pub const CMD_GPU_GET_VMMU_SEGMENT_SIZE: u32 = 0x2080_017e;
pub const VMMU_SEGMENT_SIZE_BYTES: usize = 8;

/// `NV2080_CTRL_CMD_GPU_DESCRIBE_PARTITIONS` (`ctrl2080gpu.h`, 5768 B).
pub const CMD_GPU_DESCRIBE_PARTITIONS: u32 = 0x2080_0185;
pub const DESCRIBE_PARTITIONS_BYTES: usize = 5768;

/// `NV2080_CTRL_CMD_INTERNAL_MEMSYS_SET_PARTITIONABLE_MEM` (`ctrl2080internal.h`, 40 B).
pub const CMD_INTERNAL_MEMSYS_SET_PARTITIONABLE_MEM: u32 = 0x2080_0a51;
pub const SET_PARTITIONABLE_MEM_BYTES: usize = 40;

/// `NV2080_CTRL_CMD_INTERNAL_STATIC_KMIGMGR_GET_SWIZZ_ID_FB_MEM_PAGE_RANGES`
/// (`ctrl2080internal.h`, 240 B = `15 × { u64 lo, u64 hi }`).
pub const CMD_INTERNAL_STATIC_KMIGMGR_GET_SWIZZ_ID_FB_MEM_PAGE_RANGES: u32 = 0x2080_0a66;
pub const MAX_SWIZZ_ID: usize = 15;
pub const SWIZZ_ID_RANGE_BYTES: usize = MAX_SWIZZ_ID * 16;

/// `NV2080_CTRL_GPU_PARTITION_MAX_TYPES` (`ctrl2080gpu.h:2664`).
pub const MAX_PARTITION_TYPES: usize = 90;
/// `NV2080_CTRL_GPU_DESCRIBE_PARTITIONS_PARAMS` header (`u32 descCount` + 4 B align pad).
pub const DESCRIBE_PARTITIONS_HEADER_BYTES: usize = 8;
/// `sizeof(NV2080_CTRL_GPU_DESCRIBE_PARTITIONS_INFO)` (`13 × u32` + 4 B align pad + `u64 memorySize`).
pub const PARTITION_DESC_BYTES: usize = 64;
/// Offset of `memorySize` inside `NV2080_CTRL_GPU_DESCRIBE_PARTITIONS_INFO`.
pub const PARTITION_DESC_MEMORY_SIZE_OFF: usize = 56;
/// `NV2080_CTRL_GPU_PARTITION_FLAG_MEMORY_SIZE` (`1:0`: `FULL=0`, `HALF=1`, `QUARTER=2`, `EIGHTH=3`).
pub const PARTITION_FLAG_MEMORY_SIZE_MASK: u32 = 0x3;

/// Representative swizzId queried by `kmigmgrDescribeGPUInstances_IMPL`
/// (`kernel_mig_manager.c:4119-4143`) for each `PARTITION_FLAG_MEMORY_SIZE` bucket.
pub const SWIZZ_ID_BY_MEM_FLAG: [usize; 4] = [0, 1, 3, 7];

/// Per-memory-fraction MIG GPU instance byte sizes (`[FULL, HALF, QUARTER, EIGHTH]`).
/// Valid all-zero (`Heap::zeroed()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MigPartitionMemSizes {
    pub bytes: [u64; 4],
}

impl MigPartitionMemSizes {
    pub const ZERO: Self = Self { bytes: [0; 4] };

    /// Returns `true` if at least one memory-fraction bucket has a non-zero size.
    pub const fn any_nonzero(self) -> bool {
        self.bytes[0] != 0 || self.bytes[1] != 0 || self.bytes[2] != 0 || self.bytes[3] != 0
    }

    /// Computes `[FULL, HALF, QUARTER, EIGHTH]` byte sizes from the Hopper/Blackwell
    /// `0x2080_0a66` `fbMemPageRanges[15]` reply (`kmemsysSwizzIdToVmmuSegmentsRange_GH100`,
    /// `kern_mem_sys_gh100.c:563-639`).
    ///
    /// Empty ranges (`lo > hi`, e.g. `NV_RANGE_EMPTY { 1, 0 }`) indicate HW-rejected swizzIds
    /// and yield `0` bytes for that bucket. Returns `None` on zero segment size, short buffer,
    /// or arithmetic overflow.
    pub fn from_swizz_id_ranges(vmmu_segment_size: u64, ranges: &[u8]) -> Option<Self> {
        if vmmu_segment_size == 0 || ranges.len() < SWIZZ_ID_RANGE_BYTES {
            return None;
        }
        let mut bytes = [0u64; 4];
        for (mem_idx, &swizz_id) in SWIZZ_ID_BY_MEM_FLAG.iter().enumerate() {
            let off = swizz_id * 16;
            let lo = le::get::u64(ranges, off)?;
            let hi = le::get::u64(ranges, off + 8)?;
            if lo <= hi {
                let segs = hi.checked_sub(lo)?.checked_add(1)?;
                bytes[mem_idx] = segs.checked_mul(vmmu_segment_size)?;
            }
        }
        Some(Self { bytes })
    }

    /// Ampere (`GA100`) fallback when `0x2080_0a66` returns `NV_ERR_NOT_SUPPORTED` (`0x56`),
    /// matching `kmemsysPopulateMIGGPUInstanceMemConfig_KERNEL` (`kern_mem_sys.c:752-763`)
    /// and `kmemsysSwizzIdToVmmuSegmentsRange_GA100` (`kern_mem_sys_ga100.c:249-319`).
    pub const fn from_partitionable_range_ga100(
        vmmu_segment_size: u64,
        lo: u64,
        hi: u64,
    ) -> Option<Self> {
        if vmmu_segment_size == 0 || lo > hi {
            return None;
        }
        let aligned_start = if lo == 0 {
            0
        } else {
            let rem = lo % vmmu_segment_size;
            let step = if rem == 0 {
                vmmu_segment_size
            } else {
                vmmu_segment_size - rem
            };
            let Some(v) = lo.checked_add(step) else {
                return None;
            };
            v
        };
        let Some(hi_plus_1) = hi.checked_add(1) else {
            return None;
        };
        let aligned_end = if hi_plus_1 % vmmu_segment_size == 0 {
            let Some(v) = hi.checked_sub(vmmu_segment_size) else {
                return None;
            };
            v
        } else {
            hi
        };
        if aligned_end < aligned_start {
            return Some(Self::ZERO);
        }
        let Some(span) = (aligned_end - aligned_start).checked_add(1) else {
            return None;
        };
        let total_segs = span / vmmu_segment_size;
        let splits: [(u64, u64); 4] = [(0, 1), (1, 2), (3, 4), (7, 8)];
        let mut bytes = [0u64; 4];
        let mut i = 0;
        while i < 4 {
            let (boundaries, div) = splits[i];
            let segs = total_segs.saturating_sub(boundaries) / div;
            let Some(sz) = segs.checked_mul(vmmu_segment_size) else {
                return None;
            };
            bytes[i] = sz;
            i += 1;
        }
        Some(Self { bytes })
    }

    /// Fills any zero `memorySize` entry in a `0x2080_0185` reply from `self.bytes`, leaving
    /// non-zero `memorySize` entries (e.g. vGPU or firmware-supplied values) untouched.
    /// Returns the number of descriptors updated.
    pub fn patch_describe_partitions_reply(self, params: &mut [u8]) -> usize {
        let count = describe_entry_count(params);
        let mut patched = 0usize;
        for i in 0..count {
            let base = DESCRIBE_PARTITIONS_HEADER_BYTES + i * PARTITION_DESC_BYTES;
            let mem_off = base + PARTITION_DESC_MEMORY_SIZE_OFF;
            if le::get::u64(params, mem_off) != Some(0) {
                continue;
            }
            let Some(flag) = le::get::u32(params, base) else {
                break;
            };
            let mem_idx = (flag & PARTITION_FLAG_MEMORY_SIZE_MASK) as usize;
            let size = self.bytes[mem_idx];
            if size != 0 {
                le::set::u64(params, mem_off, size);
                patched += 1;
            }
        }
        patched
    }
}

/// Number of valid descriptor entries present in a `0x2080_0185` parameter buffer, clamped to
/// both `MAX_PARTITION_TYPES` and the slice capacity.
fn describe_entry_count(params: &[u8]) -> usize {
    let Some(raw_count) = le::get::u32(params, 0) else {
        return 0;
    };
    if params.len() < DESCRIBE_PARTITIONS_HEADER_BYTES {
        return 0;
    }
    let cap = (params.len() - DESCRIBE_PARTITIONS_HEADER_BYTES) / PARTITION_DESC_BYTES;
    (raw_count as usize).min(MAX_PARTITION_TYPES).min(cap)
}

/// Returns `true` when a `0x2080_0185` reply describes at least one partition whose
/// `memorySize` field is `0` and therefore needs CPU-RM sizing.
pub fn needs_memory_size_patch(params: &[u8]) -> bool {
    let count = describe_entry_count(params);
    for i in 0..count {
        let mem_off = DESCRIBE_PARTITIONS_HEADER_BYTES
            + i * PARTITION_DESC_BYTES
            + PARTITION_DESC_MEMORY_SIZE_OFF;
        if le::get::u64(params, mem_off) == Some(0) {
            return true;
        }
    }
    false
}

/// Computes `(partitionable_mem_size, bottom_rsvd_size, top_rsvd_size)` for
/// `NV2080_CTRL_CMD_INTERNAL_MEMSYS_SET_PARTITIONABLE_MEM` (`0x2080_0a51`), matching
/// `memmgrSetPartitionableMem_IMPL` (`mem_mgr.c:2353-2509`).
///
/// Uses `pma_total` when populated and within the client heap extent `[client_base, client_last]`;
/// otherwise uses the full client heap extent. Returns `None` on zero/malformed FB bounds.
pub const fn compute_partitionable_mem_inputs(
    fb_length: u64,
    client_base: u64,
    client_last: u64,
    pma_total: u64,
) -> Option<(u64, u64, u64)> {
    if fb_length == 0 || client_base > client_last || client_last >= fb_length {
        return None;
    }
    let Some(client_extent) = (client_last - client_base).checked_add(1) else {
        return None;
    };
    let part_size = if pma_total != 0 && pma_total <= client_extent {
        pma_total
    } else {
        client_extent
    };
    let bottom_rsvd = client_base;
    let Some(used_up_to) = bottom_rsvd.checked_add(part_size) else {
        return None;
    };
    let Some(top_rsvd) = fb_length.checked_sub(used_up_to) else {
        return None;
    };
    Some((part_size, bottom_rsvd, top_rsvd))
}

/// Encodes `NV2080_CTRL_INTERNAL_MEMSYS_SET_PARTITIONABLE_MEM_PARAMS` (`0x2080_0a51`, 40 B).
pub fn encode_set_partitionable_mem(
    buf: &mut [u8],
    partitionable_mem_size: u64,
    bottom_rsvd_size: u64,
    top_rsvd_size: u64,
) -> bool {
    if buf.len() < SET_PARTITIONABLE_MEM_BYTES {
        return false;
    }
    le::idx::zero(&mut buf[..SET_PARTITIONABLE_MEM_BYTES]);
    le::set::u64(buf, 0, partitionable_mem_size);
    le::set::u64(buf, 8, bottom_rsvd_size);
    le::set::u64(buf, 16, top_rsvd_size);
    true
}

/// Decodes `[partitionableStartAddr, partitionableEndAddr]` from a `0x2080_0a51` reply.
/// Rejects empty/inverted ranges (`start > end`), matching `mem_mgr.c:2519`.
pub fn decode_set_partitionable_mem_reply(buf: &[u8]) -> Option<(u64, u64)> {
    if buf.len() < SET_PARTITIONABLE_MEM_BYTES {
        return None;
    }
    let start = le::get::u64(buf, 24)?;
    let end = le::get::u64(buf, 32)?;
    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn write_swizz_range(buf: &mut [u8], swizz_id: usize, lo: u64, hi: u64) {
        let off = swizz_id * 16;
        le::set::u64(buf, off, lo);
        le::set::u64(buf, off + 8, hi);
    }

    fn make_empty_swizz_ranges() -> [u8; SWIZZ_ID_RANGE_BYTES] {
        let mut buf = [0u8; SWIZZ_ID_RANGE_BYTES];
        for id in 0..MAX_SWIZZ_ID {
            write_swizz_range(&mut buf, id, 1, 0); // NV_RANGE_EMPTY
        }
        buf
    }

    #[test]
    fn gb202_96gb_swizz_id_ranges_match_stock_23_62_gib() {
        // GB202 96 GiB (issue #1178): 128 MiB VMMU segment, 189 segments for QUARTER
        // (1g.24gb) = 24,192 MiB = 23.625 GiB (nvidia-smi formats 23.62 GiB).
        let vmmu_seg = 128 * MIB;
        let mut ranges = make_empty_swizz_ranges();
        write_swizz_range(&mut ranges, 0, 1, 756); // FULL: 756 * 128 MiB = 94.5 GiB
        write_swizz_range(&mut ranges, 1, 1, 378); // HALF: 378 * 128 MiB = 47.25 GiB
        write_swizz_range(&mut ranges, 3, 1, 189); // QUARTER: 189 * 128 MiB = 23.625 GiB
                                                   // swizzId 7 stays NV_RANGE_EMPTY (GB202 has no 1/8 memory profiles).

        let sizes = MigPartitionMemSizes::from_swizz_id_ranges(vmmu_seg, &ranges).unwrap();
        assert!(sizes.any_nonzero());
        assert_eq!(sizes.bytes[0], 756 * 128 * MIB);
        assert_eq!(sizes.bytes[1], 378 * 128 * MIB);
        assert_eq!(sizes.bytes[2], 189 * 128 * MIB);
        assert_eq!(sizes.bytes[2], 24_192 * MIB);
        assert_eq!(sizes.bytes[3], 0);
    }

    #[test]
    fn gh100_80gb_swizz_id_ranges_populate_all_four_buckets() {
        let vmmu_seg = 128 * MIB;
        let mut ranges = make_empty_swizz_ranges();
        write_swizz_range(&mut ranges, 0, 2, 625); // 624 segs = 78 GiB
        write_swizz_range(&mut ranges, 1, 2, 313); // 312 segs = 39 GiB
        write_swizz_range(&mut ranges, 3, 2, 157); // 156 segs = 19.5 GiB
        write_swizz_range(&mut ranges, 7, 2, 79); // 78 segs = 9.75 GiB

        let sizes = MigPartitionMemSizes::from_swizz_id_ranges(vmmu_seg, &ranges).unwrap();
        assert_eq!(
            sizes.bytes,
            [
                624 * 128 * MIB,
                312 * 128 * MIB,
                156 * 128 * MIB,
                78 * 128 * MIB,
            ]
        );
    }

    #[test]
    fn swizz_id_ranges_reject_zero_segment_short_buffer_and_overflow() {
        let mut ranges = make_empty_swizz_ranges();
        assert_eq!(MigPartitionMemSizes::from_swizz_id_ranges(0, &ranges), None);
        assert_eq!(
            MigPartitionMemSizes::from_swizz_id_ranges(
                128 * MIB,
                &ranges[..SWIZZ_ID_RANGE_BYTES - 1]
            ),
            None
        );
        // All-empty ranges succeed with ZERO.
        assert_eq!(
            MigPartitionMemSizes::from_swizz_id_ranges(128 * MIB, &ranges),
            Some(MigPartitionMemSizes::ZERO)
        );
        // Overflowing segment count returns None.
        write_swizz_range(&mut ranges, 0, 0, u64::MAX);
        assert_eq!(
            MigPartitionMemSizes::from_swizz_id_ranges(128 * MIB, &ranges),
            None
        );
    }

    #[test]
    fn ga100_fallback_matches_stock_alignment_and_boundary_math() {
        let vmmu_seg = 128 * MIB;
        // Partitionable range [0x0800_0000 (128 MiB, aligned), 96 GiB - 1 GiB - 1 (aligned end+1)]:
        // aligned_start = 128 MiB + 128 MiB = 256 MiB (2 segs)
        // aligned_end   = 95 GiB - 1 - 128 MiB -> 94.875 GiB - 1
        // span = (95 GiB - 128 MiB) - 256 MiB = 94.625 GiB = 757 segs
        let lo = 128 * MIB;
        let hi = 95 * GIB - 1;
        let sizes = MigPartitionMemSizes::from_partitionable_range_ga100(vmmu_seg, lo, hi).unwrap();
        assert_eq!(sizes.bytes[0], 757 * vmmu_seg);
        assert_eq!(sizes.bytes[1], ((757 - 1) / 2) * vmmu_seg);
        assert_eq!(sizes.bytes[2], ((757 - 3) / 4) * vmmu_seg);
        assert_eq!(sizes.bytes[3], ((757 - 7) / 8) * vmmu_seg);

        // Unaligned start/end: start rounds up to next multiple, end stays unchanged.
        let unaligned = MigPartitionMemSizes::from_partitionable_range_ga100(
            vmmu_seg,
            64 * MIB,
            95 * GIB - 4096 - 1,
        )
        .unwrap();
        // aligned_start = 128 MiB; aligned_end = 95 GiB - 4096 - 1;
        // span = 94.875 GiB - 4096 -> floor / 128 MiB = 758 segs.
        assert_eq!(unaligned.bytes[0], 758 * vmmu_seg);

        // lo == 0 stays 0.
        let from_zero =
            MigPartitionMemSizes::from_partitionable_range_ga100(vmmu_seg, 0, 10 * vmmu_seg - 1)
                .unwrap();
        // aligned_start = 0, aligned_end = 9 * seg - 1 -> 9 segs.
        assert_eq!(from_zero.bytes[0], 9 * vmmu_seg);
        assert_eq!(from_zero.bytes[1], 4 * vmmu_seg);
        assert_eq!(from_zero.bytes[2], vmmu_seg);
        assert_eq!(from_zero.bytes[3], 0);

        // Inverted or zero segment rejected.
        assert_eq!(
            MigPartitionMemSizes::from_partitionable_range_ga100(0, 0, 1024),
            None
        );
        assert_eq!(
            MigPartitionMemSizes::from_partitionable_range_ga100(vmmu_seg, 200, 100),
            None
        );
    }

    #[test]
    fn patch_describe_partitions_updates_zero_entries_and_preserves_nonzero() {
        let mut buf = [0u8; DESCRIBE_PARTITIONS_BYTES];
        le::set::u32(&mut buf, 0, 4);

        // Entry 0: QUARTER (flag bits 1:0 = 2), memorySize = 0 -> patched
        let e0 = DESCRIBE_PARTITIONS_HEADER_BYTES;
        le::set::u32(&mut buf, e0, 0x0010_0002);
        le::set::u32(&mut buf, e0 + 28, 46); // smCount

        // Entry 1: HALF (flag bits 1:0 = 1), memorySize = 0 -> patched
        let e1 = e0 + PARTITION_DESC_BYTES;
        le::set::u32(&mut buf, e1, 0x0020_0001);
        le::set::u32(&mut buf, e1 + 28, 94);

        // Entry 2: FULL (flag bits 1:0 = 0), memorySize already non-zero -> preserved
        let e2 = e1 + PARTITION_DESC_BYTES;
        le::set::u32(&mut buf, e2, 0x0030_0000);
        le::set::u64(&mut buf, e2 + PARTITION_DESC_MEMORY_SIZE_OFF, 99 * GIB);

        // Entry 3: EIGHTH (flag bits 1:0 = 3), sizes.bytes[3] == 0 -> stays 0
        let e3 = e2 + PARTITION_DESC_BYTES;
        le::set::u32(&mut buf, e3, 0x0040_0003);

        assert!(needs_memory_size_patch(&buf));

        let sizes = MigPartitionMemSizes {
            bytes: [756 * 128 * MIB, 378 * 128 * MIB, 189 * 128 * MIB, 0],
        };
        assert_eq!(sizes.patch_describe_partitions_reply(&mut buf), 2);
        assert_eq!(
            le::u64(&buf, e0 + PARTITION_DESC_MEMORY_SIZE_OFF),
            189 * 128 * MIB
        );
        assert_eq!(le::u32(&buf, e0 + 28), 46);
        assert_eq!(
            le::u64(&buf, e1 + PARTITION_DESC_MEMORY_SIZE_OFF),
            378 * 128 * MIB
        );
        assert_eq!(le::u32(&buf, e1 + 28), 94);
        assert_eq!(le::u64(&buf, e2 + PARTITION_DESC_MEMORY_SIZE_OFF), 99 * GIB);
        assert_eq!(le::u64(&buf, e3 + PARTITION_DESC_MEMORY_SIZE_OFF), 0);
    }

    #[test]
    fn describe_partitions_clamps_oversized_desc_count_and_short_buffers() {
        let mut short = [0u8; 4];
        le::set::u32(&mut short, 0, 5);
        assert!(!needs_memory_size_patch(&short));
        assert_eq!(
            MigPartitionMemSizes { bytes: [1; 4] }.patch_describe_partitions_reply(&mut short),
            0
        );

        let mut two_slot = [0u8; DESCRIBE_PARTITIONS_HEADER_BYTES + 2 * PARTITION_DESC_BYTES];
        le::set::u32(&mut two_slot, 0, 999);
        assert!(needs_memory_size_patch(&two_slot));
        let patched =
            MigPartitionMemSizes { bytes: [42; 4] }.patch_describe_partitions_reply(&mut two_slot);
        assert_eq!(patched, 2);
        assert!(!needs_memory_size_patch(&two_slot));
    }

    #[test]
    fn set_partitionable_mem_encode_decode_and_input_sizing() {
        let fb = 96 * GIB;
        let client_base = 64 * MIB;
        let client_last = fb - 1024 * MIB - 1;
        let pma_total = fb - 1152 * MIB;

        let (part, bot, top) =
            compute_partitionable_mem_inputs(fb, client_base, client_last, pma_total).unwrap();
        assert_eq!(bot, client_base);
        assert_eq!(part, pma_total);
        assert_eq!(bot + part + top, fb);

        let mut buf = [0xa5u8; SET_PARTITIONABLE_MEM_BYTES];
        assert!(encode_set_partitionable_mem(&mut buf, part, bot, top));
        assert_eq!(le::u64(&buf, 0), part);
        assert_eq!(le::u64(&buf, 8), bot);
        assert_eq!(le::u64(&buf, 16), top);
        assert_eq!(le::u64(&buf, 24), 0);
        assert_eq!(le::u64(&buf, 32), 0);

        le::set::u64(&mut buf, 24, 128 * MIB);
        le::set::u64(&mut buf, 32, fb - 1024 * MIB - 1);
        assert_eq!(
            decode_set_partitionable_mem_reply(&buf),
            Some((128 * MIB, fb - 1024 * MIB - 1))
        );

        // Inverted reply range rejected.
        le::set::u64(&mut buf, 24, 1000);
        le::set::u64(&mut buf, 32, 999);
        assert_eq!(decode_set_partitionable_mem_reply(&buf), None);
    }
}
