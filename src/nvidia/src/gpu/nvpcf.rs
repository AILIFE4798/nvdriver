//! Laptop Dynamic Boost (`NVPCF` ACPI `_DSM` + `0x0000_013b`) and safety-clamped OEM TGP
//! override state machine.
//!
//! Wire formats verified against 580.178.04 `nv-kernel.o_binary` (`0x31ee10..0x3202c0`) and
//! `NV2080_CTRL_CMD_PMGR_PWR_POLICY_*` (`0x2080_a618` / `0x2080_a61d` / `0x2080_e61e` / `0x2080_a61f`):
//! - `0x0000_013b` (`NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO`, 876 B):
//!   - `+0x00`: `supportedFuncs` (`u32`, written by subfunc `2` / DSM `0`)
//!   - `+0x04`: `gpuId` (`u32`, must match a live GPU or returns `NV_ERR_INVALID_REQUEST` `0x3f`)
//!   - `+0x10`: `subFunc` (`u32`: `2` = GET_SUPPORTED, `3` = GET_DYNAMIC_PARAMS,
//!     `4` = GET_STATIC_CONFIG_TABLES, `5` = GET_POWER_MODE_INFO, `6` = SET_POWER_MODE)
//!   - `+0x42`: dynamic params table version byte (`u8`)
//!   - `+0x58`: power mode entry count (`u32`), `+0x5c + i * 0x18`: power mode entries
//!   - `+0x35c`: `bVersion2x` (`u8`), `+0x35d`: `tableVersion` (`u8`), `+0x360`: `bValid` (`u32`)
//!   - `+0x364`: `setPowerMode` input (`u32`)
//! - `0x2080_a618` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`, 8620 B):
//!   - `+0x28`: `policyIdxs[0]` (TGP policy table slot; semantic arb index `0x01`)
//!   - `+0x2a`: `policyIdxs[2]` (rated TGP policy table slot; semantic arb index `0x08`)
//!   - `+0x47`: `policyIdxMap[3]` (semantic fallback policy table slot; semantic arb index `0x03`)
//!   - `+0x58 + slot * 228`: per-policy descriptor (`+0x08` = `limitMin` mW, `+0x0c` = `limitRated` mW,
//!     `+0x10` = `limitMax` mW)

use nv_rs_abi::NvStatus;

use crate::le::{get, idx, set};
use crate::rmapi::status;

pub const CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO: u32 = 0x0000_013b;
pub const LEN_NVPCF_GET_POWER_MODE_INFO_580: usize = 876;

pub const NVPCF_SUBFUNC_GET_SUPPORTED: u32 = 2;
pub const NVPCF_SUBFUNC_GET_DYNAMIC_PARAMS: u32 = 3;
pub const NVPCF_SUBFUNC_GET_STATIC_CONFIG_TABLES: u32 = 4;
pub const NVPCF_SUBFUNC_GET_POWER_MODE_INFO: u32 = 5;
pub const NVPCF_SUBFUNC_SET_POWER_MODE: u32 = 6;

pub const NVPCF_DSM_FUNC_GET_SUPPORTED: u32 = 0;
pub const NVPCF_DSM_FUNC_GET_STATIC_CONFIG_TABLES: u32 = 1;
pub const NVPCF_DSM_FUNC_GET_DYNAMIC_PARAMS: u32 = 2;
pub const NVPCF_DSM_FUNC_GET_POWER_MODE_INFO: u32 = 8;
pub const NVPCF_DSM_FUNC_SET_POWER_MODE: u32 = 9;

/// Minimum scratch buffer capacity (`>= 256` B) required for NVPCF DSM exchanges.
pub const NVPCF_DSM_SCRATCH_BYTES: usize = 256;

const NVPCF_DSM_DYNAMIC_LEN: usize = 0xf5; // 245 B
const NVPCF_DSM_STATIC_MAX_LEN: usize = 0xff; // 255 B
const NVPCF_DSM_POWER_MODE_LEN: usize = 0x8c; // 140 B
const NVPCF_DSM_SET_MODE_LEN: usize = 7;

pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const LEN_PMGR_PWR_POLICY_GET_INFO: usize = 8_620;
pub const CMD_PMGR_PWR_POLICY_LIMIT_ARB_INPUT_GET: u32 = 0x2080_a61d;
pub const CMD_PMGR_PWR_POLICY_LIMIT_ARB_INPUT_SET: u32 = 0x2080_e61e;
pub const LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT: usize = 12;

/// `NV2080_CTRL_PMGR_PWR_POLICY_LIMIT_INPUT_CLIENT_IDX_RM` used by NVML (`nvidia-smi -pl`).
pub const PMGR_LIMIT_CLIENT_IDX_RM: u8 = 0xfd;
/// Arbiter reset sentinel (`0xffff_ffff`) accepted by `0x2080_e61e` for `client_idx != 0xfe`.
pub const PMGR_LIMIT_RESET_MW: u32 = 0xffff_ffff;

const PWR_POLICY_TABLE_OFFSET: usize = 0x0058;
const PWR_POLICY_ENTRY_STRIDE: usize = 228;
const PWR_POLICY_MAX_SLOTS: usize = 32;
const MIN_VALID_TGP_MW: u32 = 1_000; // 1 W
const MAX_VALID_TGP_MW: u32 = 1_000_000; // 1000 W

/// Verifies the 8-bit wrapping sum-to-zero checksum required on `NVPCF` static config tables.
#[inline]
pub fn verify_zero_sum_checksum(data: &[u8]) -> bool {
    if data.len() < 2 {
        return false;
    }
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < data.len() {
        sum = sum.wrapping_add(data[i]);
        i += 1;
    }
    sum == 0
}

#[inline]
fn rd_i16_scaled_125(buf: &[u8], off: usize) -> Option<u32> {
    let raw = get::u16(buf, off)? as i16;
    Some(i32::from(raw).wrapping_mul(125) as u32)
}

/// Executes one host-side `0x0000_013b` (`NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO`)
/// request using caller-provided ACPI `_DSM` evaluator `dsm_eval(dsm_subfunc, in_buf, out_buf)`.
///
/// `scratch_in` and `scratch_out` must each be at least [`NVPCF_DSM_SCRATCH_BYTES`] bytes.
/// `dsm_eval` returns `Some(out_len)` on ACPI success or `None` when `_DSM` is unsupported/failed.
#[inline(never)]
pub fn handle_nvpcf_013b<F>(
    params: &mut [u8],
    gpu_present: bool,
    caller_is_admin: bool,
    scratch_in: &mut [u8],
    scratch_out: &mut [u8],
    mut dsm_eval: F,
) -> NvStatus
where
    F: FnMut(u32, &[u8], &mut [u8]) -> Option<usize>,
{
    if params.len() < LEN_NVPCF_GET_POWER_MODE_INFO_580
        || scratch_in.len() < NVPCF_DSM_SCRATCH_BYTES
        || scratch_out.len() < NVPCF_DSM_SCRATCH_BYTES
    {
        return status::INVALID_PARAM_STRUCT;
    }
    if !gpu_present {
        return status::INVALID_REQUEST;
    }
    let subfunc = get::u32(params, 0x10).unwrap_or(0);
    match subfunc {
        NVPCF_SUBFUNC_GET_SUPPORTED => {
            idx::zero(&mut scratch_out[..4]);
            let Some(out_len) = dsm_eval(NVPCF_DSM_FUNC_GET_SUPPORTED, &[], &mut scratch_out[..4])
            else {
                return status::NOT_SUPPORTED;
            };
            if out_len != 4 || (scratch_out[0] & 1) == 0 {
                return status::NOT_SUPPORTED;
            }
            let mask = get::u32(scratch_out, 0).unwrap_or(0);
            set::u32(params, 0x00, mask);
            status::OK
        }
        NVPCF_SUBFUNC_GET_DYNAMIC_PARAMS => {
            let req_ver = params[0x42];
            idx::zero(&mut scratch_in[..NVPCF_DSM_DYNAMIC_LEN]);
            idx::zero(&mut scratch_out[..NVPCF_DSM_DYNAMIC_LEN]);
            scratch_in[0] = req_ver;
            scratch_in[1] = 0x05;
            scratch_in[2] = 0x10;
            scratch_in[3] = 0x1c;
            scratch_in[4] = 0x00;
            let Some(out_len) = dsm_eval(
                NVPCF_DSM_FUNC_GET_DYNAMIC_PARAMS,
                &scratch_in[..NVPCF_DSM_DYNAMIC_LEN],
                &mut scratch_out[..NVPCF_DSM_DYNAMIC_LEN],
            ) else {
                return status::NOT_SUPPORTED;
            };
            if !(0x15..=NVPCF_DSM_DYNAMIC_LEN).contains(&out_len)
                || scratch_out[1] != 0x05
                || scratch_out[2] != 0x10
                || scratch_out[3] != 0x1c
            {
                return status::INVALID_STATE;
            }
            let num_entries = usize::from(scratch_out[4]);
            let needed = 0x15usize.saturating_add(num_entries.saturating_mul(0x1c));
            if needed > out_len {
                return status::INVALID_STATE;
            }
            let common_p0 = rd_i16_scaled_125(scratch_out, 0x05).unwrap_or(0);
            let common_p1 = rd_i16_scaled_125(scratch_out, 0x07).unwrap_or(0);
            let mut i = 0usize;
            while i < num_entries {
                let off = 0x15 + i * 0x1c;
                let flags = get::u32(scratch_out, off).unwrap_or(0);
                set::u64(params, 0x2c, 10_000_000);
                params[0x40] = (((flags >> 8) ^ 1) & 1) as u8;
                params[0x41] = (((flags >> 9) ^ 1) & 1) as u8;
                set::u32(params, 0x14, common_p0);
                let w4_lo = rd_i16_scaled_125(scratch_out, off + 0x04).unwrap_or(0);
                let w4_hi = rd_i16_scaled_125(scratch_out, off + 0x06).unwrap_or(0);
                let w8 = rd_i16_scaled_125(scratch_out, off + 0x08).unwrap_or(0);
                let wc = rd_i16_scaled_125(scratch_out, off + 0x0c).unwrap_or(0);
                set::u32(params, 0x18, w4_lo);
                set::u32(params, 0x1c, w8);
                set::u32(params, 0x20, wc);
                if req_ver <= 0x21 {
                    set::u32(params, 0x24, common_p1);
                    set::u32(params, 0x28, w4_hi);
                } else if req_ver > 0x22 {
                    set::u32(params, 0x34, get::u32(scratch_out, off + 0x10).unwrap_or(0));
                    if req_ver > 0x23 {
                        set::u64(params, 0x38, get::u64(scratch_out, off + 0x14).unwrap_or(0));
                    }
                }
                i += 1;
            }
            status::OK
        }
        NVPCF_SUBFUNC_GET_STATIC_CONFIG_TABLES => {
            idx::zero(&mut scratch_out[..NVPCF_DSM_STATIC_MAX_LEN]);
            let Some(out_len) = dsm_eval(
                NVPCF_DSM_FUNC_GET_STATIC_CONFIG_TABLES,
                &[],
                &mut scratch_out[..NVPCF_DSM_STATIC_MAX_LEN],
            ) else {
                return status::NOT_SUPPORTED;
            };
            if !(2..=NVPCF_DSM_STATIC_MAX_LEN).contains(&out_len)
                || !verify_zero_sum_checksum(&scratch_out[..out_len])
            {
                return status::NOT_SUPPORTED;
            }
            let body_len = out_len - 1;
            if body_len < 4 {
                return status::INVALID_STATE;
            }
            if scratch_out[0] != 0x20 || scratch_out[1] != 0x03 || scratch_out[2] != 0x01 {
                return status::NOT_SUPPORTED;
            }
            let cfg_byte = scratch_out[3];
            params[0x53] = cfg_byte & 0x0f;
            params[0x54] = (cfg_byte >> 4) & 0x0f;
            if body_len == 4 {
                return status::OK;
            }
            let sub = &scratch_out[4..body_len];
            if sub.len() < 4 {
                return status::INVALID_STATE;
            }
            let sub_ver = sub[0];
            if !(0x22..=0x25).contains(&sub_ver) {
                return status::NOT_SUPPORTED;
            }
            let hdr_sz = usize::from(sub[1]);
            let entry_sz = usize::from(sub[2]);
            let count = usize::from(sub[3]);
            if hdr_sz != 4 || entry_sz != 5 || count == 0 || 4 + count * 5 != sub.len() {
                return status::INVALID_STATE;
            }
            let mut i = 0usize;
            while i < count {
                let entry_type = sub[4 + i * 5];
                if entry_type == 2 {
                    set::u32(params, 0x46, 1);
                    params[0x4c] = 0;
                    set::u32(params, 0x4e, 0);
                    params[0x52] = 0;
                }
                i += 1;
            }
            status::OK
        }
        NVPCF_SUBFUNC_GET_POWER_MODE_INFO => {
            set::u32(params, 0x360, 0);
            idx::zero(&mut scratch_out[..NVPCF_DSM_POWER_MODE_LEN]);
            let Some(out_len) = dsm_eval(
                NVPCF_DSM_FUNC_GET_POWER_MODE_INFO,
                &[],
                &mut scratch_out[..NVPCF_DSM_POWER_MODE_LEN],
            ) else {
                return status::NOT_SUPPORTED;
            };
            if !(4..=NVPCF_DSM_POWER_MODE_LEN).contains(&out_len) {
                return status::INVALID_STATE;
            }
            let ver = scratch_out[0];
            let hdr_sz = usize::from(scratch_out[1]);
            let entry_sz = usize::from(scratch_out[2]);
            let count = usize::from(scratch_out[3]);
            if hdr_sz != 4 || !(1..=8).contains(&count) {
                return status::INVALID_STATE;
            }
            if ver == 0x20 {
                if entry_sz != 9 || 4 + count * 9 > out_len {
                    return status::INVALID_STATE;
                }
                let mut i = 0usize;
                while i < count {
                    let src = 4 + i * 9;
                    let dst = 0x5c + i * 0x18;
                    params[dst] = scratch_out[src];
                    set::u32(
                        params,
                        dst + 0x04,
                        get::u32(scratch_out, src + 1).unwrap_or(0),
                    );
                    set::u32(params, dst + 0x08, 0);
                    set::u32(params, dst + 0x0c, 0);
                    set::u32(params, dst + 0x10, 0xffff_ffff);
                    set::u32(
                        params,
                        dst + 0x14,
                        get::u32(scratch_out, src + 5).unwrap_or(0),
                    );
                    i += 1;
                }
            } else if ver == 0x10 {
                if entry_sz != 17 || 4 + count * 17 > out_len {
                    return status::INVALID_STATE;
                }
                let mut i = 0usize;
                while i < count {
                    let src = 4 + i * 17;
                    let dst = 0x5c + i * 0x18;
                    params[dst] = scratch_out[src];
                    set::u32(
                        params,
                        dst + 0x04,
                        get::u32(scratch_out, src + 1).unwrap_or(0),
                    );
                    set::u32(
                        params,
                        dst + 0x08,
                        get::u32(scratch_out, src + 5).unwrap_or(0),
                    );
                    set::u32(
                        params,
                        dst + 0x0c,
                        get::u32(scratch_out, src + 9).unwrap_or(0),
                    );
                    set::u32(
                        params,
                        dst + 0x10,
                        get::u32(scratch_out, src + 13).unwrap_or(0),
                    );
                    set::u32(params, dst + 0x14, 0);
                    i += 1;
                }
            } else {
                return status::NOT_SUPPORTED;
            }
            set::u32(params, 0x58, count as u32);
            // Validate strictly decreasing percentages starting at 100% (0x64).
            if params[0x5c] != 0x64 {
                return status::INVALID_STATE;
            }
            let mut prev = 0x64u8;
            let mut i = 1usize;
            while i < count {
                let pct = params[0x5c + i * 0x18];
                if pct >= prev {
                    return status::INVALID_STATE;
                }
                prev = pct;
                i += 1;
            }
            params[0x35d] = ver;
            params[0x35c] = u8::from(ver > 0x1f);
            set::u32(params, 0x360, 1);
            status::OK
        }
        NVPCF_SUBFUNC_SET_POWER_MODE => {
            if !caller_is_admin {
                return status::INSUFFICIENT_PERMISSIONS;
            }
            idx::zero(&mut scratch_in[..NVPCF_DSM_SET_MODE_LEN]);
            idx::zero(&mut scratch_out[..NVPCF_DSM_SET_MODE_LEN]);
            scratch_in[0] = 0x10;
            scratch_in[1] = 0x03;
            scratch_in[2] = 0x04;
            let mode = get::u32(params, 0x364).unwrap_or(0);
            set::u32(scratch_in, 3, mode);
            if dsm_eval(
                NVPCF_DSM_FUNC_SET_POWER_MODE,
                &scratch_in[..NVPCF_DSM_SET_MODE_LEN],
                &mut scratch_out[..NVPCF_DSM_SET_MODE_LEN],
            )
            .is_some()
            {
                status::OK
            } else {
                status::NOT_SUPPORTED
            }
        }
        _ => status::NOT_SUPPORTED,
    }
}

/// Discovered VBIOS TGP power policy limits from `0x2080_a618`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TgpPolicyEnvelope {
    /// Semantic policy index passed to `0x2080_a61d` / `0x2080_e61e` / `0x2080_a61f`.
    pub arb_policy_idx: u8,
    /// Concrete policy entry slot in the `0x2080_a618` table (`0..32`).
    pub table_slot: u8,
    /// Minimum safe VBIOS power limit in mW.
    pub limit_min_mw: u32,
    /// Rated/default VBIOS power limit in mW.
    pub limit_rated_mw: u32,
    /// Physical VBIOS ceiling in mW (hard upper clamp).
    pub limit_max_mw: u32,
}

impl TgpPolicyEnvelope {
    /// Clamps a requested non-zero TGP limit strictly to `[limit_min_mw, limit_max_mw]`.
    #[inline]
    pub const fn clamp_mw(self, requested_mw: u32) -> u32 {
        if requested_mw < self.limit_min_mw {
            self.limit_min_mw
        } else if requested_mw > self.limit_max_mw {
            self.limit_max_mw
        } else {
            requested_mw
        }
    }
}

/// Parses all valid VBIOS TGP power policy descriptors (`0x01`, `0x08`, `0x03`) from an
/// 8,620-byte `0x2080_a618` (`PMGR_PWR_POLICY_GET_INFO`) reply, pairing each semantic arbiter
/// index with its own table slot and `[limitMin, limitRated, limitMax]` envelope.
#[inline(never)]
pub fn parse_tgp_policy_envelopes(info: &[u8]) -> ([TgpPolicyEnvelope; 3], usize) {
    let mut out = [TgpPolicyEnvelope::default(); 3];
    let mut count = 0usize;
    if info.len() < LEN_PMGR_PWR_POLICY_GET_INFO {
        return (out, 0);
    }
    let slots = [
        (0x28usize, 0x01u8),
        (0x2ausize, 0x08u8),
        (0x47usize, 0x03u8),
    ];
    let mut i = 0usize;
    while i < slots.len() {
        let (off, arb_policy_idx) = slots[i];
        let table_slot = info[off];
        if table_slot < PWR_POLICY_MAX_SLOTS as u8 {
            let base = PWR_POLICY_TABLE_OFFSET + usize::from(table_slot) * PWR_POLICY_ENTRY_STRIDE;
            if let (Some(limit_min_mw), Some(limit_rated_mw), Some(limit_max_mw)) = (
                get::u32(info, base + 0x08),
                get::u32(info, base + 0x0c),
                get::u32(info, base + 0x10),
            ) {
                if limit_min_mw >= MIN_VALID_TGP_MW
                    && limit_min_mw <= limit_max_mw
                    && limit_max_mw <= MAX_VALID_TGP_MW
                {
                    out[count] = TgpPolicyEnvelope {
                        arb_policy_idx,
                        table_slot,
                        limit_min_mw,
                        limit_rated_mw,
                        limit_max_mw,
                    };
                    count += 1;
                }
            }
        }
        i += 1;
    }
    (out, count)
}

/// Per-GPU `/proc/driver/nvidia/gpus/<bdf>/power` `Laptop TGP Override` status codes.
/// Shared with `NV_RS_LAPTOP_TGP_STATUS_*` in `kernel-open/nvidia/rmapi_node.c`.
pub const LAPTOP_TGP_STATUS_UNSET: u8 = 0;
pub const LAPTOP_TGP_STATUS_NON_MOBILE: u8 = 1;
pub const LAPTOP_TGP_STATUS_DEFAULT: u8 = 2;
pub const LAPTOP_TGP_STATUS_APPLIED: u8 = 3;
pub const LAPTOP_TGP_STATUS_DC_INACTIVE: u8 = 4;
pub const LAPTOP_TGP_STATUS_YIELDED: u8 = 5;
pub const LAPTOP_TGP_STATUS_UNSUPPORTED: u8 = 6;
pub const LAPTOP_TGP_STATUS_NOT_APPLIED: u8 = 7;
pub const LAPTOP_TGP_STATUS_PENDING: u8 = 8;
pub const LAPTOP_TGP_STATUS_RESTORE_PENDING: u8 = 9;

/// Outcome of probing every candidate VBIOS TGP policy envelope via `0x2080_a61d`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TgpProbeOutcome {
    /// A candidate policy index accepted `0x2080_a61d` with a decodable limit.
    Ready(TgpPolicyEnvelope),
    /// Every candidate returned a permanent unsupported RM status (or none existed).
    Unsupported { last_status: u32 },
    /// No candidate succeeded and at least one returned a non-permanent RM/transport error.
    TransientError { last_status: u32 },
}

/// Evaluates every candidate VBIOS envelope in `envs` via `probe_fn(arb_policy_idx)`
/// (`Ok(())` = readable/accepted, `Err((status, is_permanent))` = rejected).
///
/// Every candidate is tried before reporting failure so a non-permanent error such as
/// `NV_ERR_INVALID_STATE` (`0x40`) on one semantic index does not shadow a working fallback.
#[inline(never)]
pub fn select_tgp_policy_envelope(
    envs: &[TgpPolicyEnvelope],
    mut probe_fn: impl FnMut(u8) -> Result<(), (u32, bool)>,
) -> TgpProbeOutcome {
    let mut saw_transient = false;
    let mut transient_status = 0u32;
    let mut perm_status = 0u32;
    let mut i = 0usize;
    while i < envs.len() {
        let env = envs[i];
        match probe_fn(env.arb_policy_idx) {
            Ok(()) => return TgpProbeOutcome::Ready(env),
            Err((st, true)) => {
                if perm_status == 0 {
                    perm_status = st;
                }
            }
            Err((st, false)) => {
                saw_transient = true;
                if st != 0 {
                    transient_status = st;
                }
            }
        }
        i += 1;
    }
    if saw_transient {
        TgpProbeOutcome::TransientError {
            last_status: transient_status,
        }
    } else {
        TgpProbeOutcome::Unsupported {
            last_status: perm_status,
        }
    }
}

/// Inputs for classifying the live per-GPU procfs `Laptop TGP Override` status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaptopTgpStatusInput {
    pub allow_override: bool,
    pub is_mobile: bool,
    pub ac_online: bool,
    pub raw_target_mw: u32,
    pub applied_mw: u32,
    pub uncertain: bool,
    pub restore_pending: bool,
    pub ext_reconcile_pending: bool,
    pub yielded_to_external: bool,
    pub unsupported: bool,
    pub retries_exhausted: bool,
    pub pending_retry: bool,
    pub last_status: u32,
}

/// Classifies the live per-GPU procfs state `(status_code, applied_mw, last_status)`.
#[inline]
pub const fn classify_laptop_tgp_status(inp: LaptopTgpStatusInput) -> (u8, u32, u32) {
    if inp.restore_pending {
        return (LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, inp.last_status);
    }
    if !inp.allow_override {
        return (LAPTOP_TGP_STATUS_UNSET, 0, 0);
    }
    if !inp.is_mobile {
        return (LAPTOP_TGP_STATUS_NON_MOBILE, 0, 0);
    }
    if inp.ext_reconcile_pending {
        return (LAPTOP_TGP_STATUS_PENDING, 0, inp.last_status);
    }
    let active_mw = if inp.uncertain { 0 } else { inp.applied_mw };
    if active_mw != 0 && !inp.pending_retry && !inp.retries_exhausted && !inp.unsupported {
        return (LAPTOP_TGP_STATUS_APPLIED, active_mw, 0);
    }
    if inp.raw_target_mw == 0 {
        return (LAPTOP_TGP_STATUS_DEFAULT, 0, 0);
    }
    if inp.yielded_to_external {
        return (LAPTOP_TGP_STATUS_YIELDED, 0, 0);
    }
    if !inp.ac_online {
        return (LAPTOP_TGP_STATUS_DC_INACTIVE, 0, 0);
    }
    if inp.unsupported {
        return (LAPTOP_TGP_STATUS_UNSUPPORTED, active_mw, inp.last_status);
    }
    if inp.retries_exhausted {
        return (LAPTOP_TGP_STATUS_NOT_APPLIED, active_mw, inp.last_status);
    }
    if inp.pending_retry {
        return (LAPTOP_TGP_STATUS_PENDING, active_mw, inp.last_status);
    }
    (LAPTOP_TGP_STATUS_NOT_APPLIED, active_mw, inp.last_status)
}

/// Parses the primary TGP policy index and VBIOS `[limitMin, limitRated, limitMax]` envelope
/// from an 8,620-byte `0x2080_a618` (`PMGR_PWR_POLICY_GET_INFO`) reply.
#[inline(never)]
pub fn parse_tgp_policy_envelope(info: &[u8]) -> Option<TgpPolicyEnvelope> {
    let (envs, count) = parse_tgp_policy_envelopes(info);
    (count > 0).then_some(envs[0])
}

/// Encodes a 12-byte `0x2080_a61d` (`PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET`) request.
#[inline]
pub fn encode_arb_input_get_req(buf: &mut [u8], policy_idx: u8) -> bool {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT {
        return false;
    }
    idx::zero(&mut buf[..LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT]);
    buf[0] = policy_idx;
    buf[1] = PMGR_LIMIT_CLIENT_IDX_RM;
    true
}

/// Decodes the arbitrated input limit in mW from a 12-byte `0x2080_a61d` reply.
#[inline]
pub fn decode_arb_input_mw(buf: &[u8]) -> Option<u32> {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT {
        return None;
    }
    let mw = get::u32(buf, 4)?;
    if mw == PMGR_LIMIT_RESET_MW || (MIN_VALID_TGP_MW..=MAX_VALID_TGP_MW).contains(&mw) {
        Some(mw)
    } else {
        None
    }
}

/// Encodes a 12-byte `0x2080_e61e` (`PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET`) request.
#[inline]
pub fn encode_arb_input_set_req(buf: &mut [u8], policy_idx: u8, limit_mw: u32) -> bool {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT {
        return false;
    }
    idx::zero(&mut buf[..LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT]);
    buf[0] = policy_idx;
    buf[1] = PMGR_LIMIT_CLIENT_IDX_RM;
    set::u32(buf, 4, limit_mw);
    true
}

/// Action decided by [`LaptopTgpGuard::plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaptopTgpAction {
    /// No PMGR write needed.
    Noop,
    /// Apply strictly VBIOS-clamped TGP limit in mW (on AC only).
    Apply { target_mw: u32 },
    /// Restore previously saved arbiter input (or `PMGR_LIMIT_RESET_MW`) on DC unplug, clear, or teardown.
    Restore { restore_mw: u32 },
}

/// Non-bypassable safety state machine for opt-in laptop TGP overrides (all-zero valid).
///
/// Hard safety invariants:
/// 1. Only activates when `allow_override && is_mobile && ac_online && target_mw > 0`.
/// 2. Immediately emits [`LaptopTgpAction::Restore`] whenever `ac_online` becomes `false` (DC/battery),
///    `target_mw` becomes `0`, or teardown/suspend runs.
/// 3. Clamps every applied limit strictly to `[envelope.limit_min_mw, envelope.limit_max_mw]`.
/// 4. Never alters thermal slowdown/shutdown controls (`0x2080_852a`/`852c`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaptopTgpGuard {
    /// Saved pre-override arbiter limit (`0` = none saved; `PMGR_LIMIT_RESET_MW` = reset sentinel).
    saved_orig_mw: u32,
    /// Currently confirmed override limit applied to GSP-RM (`0` = no override active).
    applied_mw: u32,
    /// Unconfirmed driver-attempted override targets that may currently be live in firmware.
    driver_candidates: [u32; 4],
    driver_candidate_count: u8,
    driver_candidates_overflowed: bool,
    /// True if a prior `0x2080_e61e` write had an ambiguous post-publication outcome.
    uncertain: bool,
    /// True when an unconfirmed teardown baseline was carried over and must be restored before
    /// any new override target is applied on this runtime.
    carried_restore_pending: bool,
}

impl LaptopTgpGuard {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            saved_orig_mw: 0,
            applied_mw: 0,
            driver_candidates: [0; 4],
            driver_candidate_count: 0,
            driver_candidates_overflowed: false,
            uncertain: false,
            carried_restore_pending: false,
        }
    }
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.applied_mw != 0 || self.uncertain || self.carried_restore_pending
    }

    #[inline]
    pub const fn has_saved_orig(&self) -> bool {
        self.saved_orig_mw != 0
    }

    #[inline]
    pub const fn has_carried_restore(&self) -> bool {
        self.carried_restore_pending
    }

    /// Records the original arbiter limit read before the first override write.
    #[inline]
    pub fn record_orig_limit(&mut self, orig_mw: u32) {
        if self.saved_orig_mw == 0 {
            self.saved_orig_mw = if orig_mw != 0 {
                orig_mw
            } else {
                PMGR_LIMIT_RESET_MW
            };
        }
    }

    /// Discards an unused pre-SET saved baseline if the apply was abandoned before activating,
    /// so the next first apply re-reads a fresh baseline from firmware.
    #[inline]
    pub fn clear_unused_orig(&mut self) {
        if !self.is_active() {
            self.saved_orig_mw = 0;
        }
    }

    /// Marks a pending restore of a pre-existing baseline carried over across a teardown whose
    /// rollback could not be confirmed; forces confirmed restoration before any new apply.
    #[inline]
    pub fn restore_carried_baseline(&mut self, orig_mw: u32) {
        self.saved_orig_mw = if orig_mw != 0 {
            orig_mw
        } else {
            PMGR_LIMIT_RESET_MW
        };
        self.uncertain = true;
        self.carried_restore_pending = true;
    }

    #[inline]
    pub const fn applied_mw(&self) -> u32 {
        self.applied_mw
    }

    #[inline]
    pub const fn is_uncertain(&self) -> bool {
        self.uncertain
    }

    #[inline]
    pub const fn restore_target_mw(&self) -> u32 {
        if self.saved_orig_mw != 0 {
            self.saved_orig_mw
        } else {
            PMGR_LIMIT_RESET_MW
        }
    }

    /// Computes the next safe PMGR arbiter action given current policy, AC status, and target.
    #[inline]
    pub fn plan(
        &self,
        allow_override: bool,
        is_mobile: bool,
        ac_online: bool,
        requested_mw: u32,
        envelope: TgpPolicyEnvelope,
    ) -> LaptopTgpAction {
        if self.carried_restore_pending {
            return LaptopTgpAction::Restore {
                restore_mw: self.restore_target_mw(),
            };
        }
        if !allow_override || !is_mobile || !ac_online || requested_mw == 0 {
            if self.is_active() {
                return LaptopTgpAction::Restore {
                    restore_mw: self.restore_target_mw(),
                };
            }
            return LaptopTgpAction::Noop;
        }
        let clamped_mw = envelope.clamp_mw(requested_mw);
        if !self.uncertain && self.applied_mw == clamped_mw {
            return LaptopTgpAction::Noop;
        }
        LaptopTgpAction::Apply {
            target_mw: clamped_mw,
        }
    }

    /// Computes the restore action required on suspend, remove, or module unload.
    #[inline]
    pub fn plan_teardown(&self) -> LaptopTgpAction {
        if self.is_active() {
            LaptopTgpAction::Restore {
                restore_mw: self.restore_target_mw(),
            }
        } else {
            LaptopTgpAction::Noop
        }
    }

    #[inline]
    pub fn on_apply_ok(&mut self, applied_mw: u32) {
        self.applied_mw = applied_mw;
        self.driver_candidates = [0; 4];
        self.driver_candidate_count = 0;
        self.driver_candidates_overflowed = false;
        self.uncertain = false;
    }

    #[inline]
    pub fn on_restore_ok(&mut self) {
        self.applied_mw = 0;
        self.saved_orig_mw = 0;
        self.driver_candidates = [0; 4];
        self.driver_candidate_count = 0;
        self.driver_candidates_overflowed = false;
        self.uncertain = false;
        self.carried_restore_pending = false;
    }

    /// Records an ambiguous post-publication driver apply of `attempted_mw` so a later
    /// readback matching `attempted_mw` cannot be misclassified as an external takeover.
    #[inline]
    pub fn on_ambiguous_apply(&mut self, attempted_mw: u32) {
        self.uncertain = true;
        if attempted_mw == 0
            || attempted_mw == self.applied_mw
            || attempted_mw == self.restore_target_mw()
        {
            return;
        }
        let n = usize::from(self.driver_candidate_count).min(self.driver_candidates.len());
        let mut i = 0;
        while i < n {
            if self.driver_candidates[i] == attempted_mw {
                return;
            }
            i += 1;
        }
        if n < self.driver_candidates.len() {
            self.driver_candidates[n] = attempted_mw;
            self.driver_candidate_count = (n + 1) as u8;
        } else {
            self.driver_candidates_overflowed = true;
        }
    }

    #[inline]
    pub fn on_ambiguous_write(&mut self) {
        self.uncertain = true;
    }

    /// Returns `true` ONLY when a live `0x2080_a61d` readback `cur_mw` matches the external
    /// request `ext_requested_mw` (including firmware normalizing `PMGR_LIMIT_RESET_MW` to the
    /// VBIOS rated limit `rated_mw`) AND cannot be explained by any value this driver may have
    /// programmed (`applied_mw`, `restore_target_mw()`, or any unconfirmed driver candidate).
    /// When the writers cannot be distinguished (including same-value external writes or an
    /// overflowed candidate set), returns `false` so the rollback baseline stays protected.
    #[inline]
    pub fn readback_proves_external_takeover(
        &self,
        cur_mw: u32,
        ext_requested_mw: u32,
        rated_mw: u32,
    ) -> bool {
        let matches_ext = cur_mw == ext_requested_mw
            || (ext_requested_mw == PMGR_LIMIT_RESET_MW && rated_mw != 0 && cur_mw == rated_mw);
        if cur_mw == 0 || !matches_ext || self.driver_candidates_overflowed {
            return false;
        }
        if cur_mw == self.applied_mw || cur_mw == self.restore_target_mw() {
            return false;
        }
        let n = usize::from(self.driver_candidate_count).min(self.driver_candidates.len());
        let mut i = 0;
        while i < n {
            if self.driver_candidates[i] == cur_mw {
                return false;
            }
            i += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvpcf_013b_validates_gpu_and_decodes_all_five_subfuncs() {
        let mut params = [0u8; LEN_NVPCF_GET_POWER_MODE_INFO_580];
        let mut s_in = [0u8; NVPCF_DSM_SCRATCH_BYTES];
        let mut s_out = [0u8; NVPCF_DSM_SCRATCH_BYTES];

        // Absent GPU -> INVALID_REQUEST (0x3f), matching 580.178.04.
        assert_eq!(
            handle_nvpcf_013b(
                &mut params,
                false,
                true,
                &mut s_in,
                &mut s_out,
                |_, _, _| None
            ),
            status::INVALID_REQUEST
        );

        // Unsupported subfunc -> NOT_SUPPORTED (0x56).
        set::u32(&mut params, 0x10, 99);
        assert_eq!(
            handle_nvpcf_013b(&mut params, true, true, &mut s_in, &mut s_out, |_, _, _| {
                None
            }),
            status::NOT_SUPPORTED
        );

        // Subfunc 2 (GET_SUPPORTED -> DSM 0): requires bit 0 set and length 4.
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_GET_SUPPORTED);
        assert_eq!(
            handle_nvpcf_013b(
                &mut params,
                true,
                false,
                &mut s_in,
                &mut s_out,
                |fn_id, _, out| {
                    assert_eq!(fn_id, NVPCF_DSM_FUNC_GET_SUPPORTED);
                    set::u32(out, 0, 0x0000_0307);
                    Some(4)
                }
            ),
            status::OK
        );
        assert_eq!(get::u32(&params, 0x00), Some(0x0000_0307));

        // Subfunc 4 (GET_STATIC_CONFIG_TABLES -> DSM 1): verifies zero-sum checksum.
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_GET_STATIC_CONFIG_TABLES);
        let bad_st = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |fn_id, _, out| {
                assert_eq!(fn_id, NVPCF_DSM_FUNC_GET_STATIC_CONFIG_TABLES);
                out[0..5].copy_from_slice(&[0x20, 0x03, 0x01, 0x25, 0x01]); // bad sum
                Some(5)
            },
        );
        assert_eq!(bad_st, status::NOT_SUPPORTED);

        let ok_st = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |fn_id, _, out| {
                assert_eq!(fn_id, NVPCF_DSM_FUNC_GET_STATIC_CONFIG_TABLES);
                // 4-byte outer table + 9-byte subtable (ver 0x24, hdr 4, ent 5, count 1, type 2) + checksum
                let body = [
                    0x20u8, 0x03, 0x01, 0x25, 0x24, 0x04, 0x05, 0x01, 0x02, 0, 0, 0, 0,
                ];
                let sum = body.iter().fold(0u8, |a, &b| a.wrapping_add(b));
                out[..body.len()].copy_from_slice(&body);
                out[body.len()] = sum.wrapping_neg();
                Some(body.len() + 1)
            },
        );
        assert_eq!(ok_st, status::OK);
        assert_eq!(params[0x53], 0x5);
        assert_eq!(params[0x54], 0x2);
        assert_eq!(get::u32(&params, 0x46), Some(1));

        // Subfunc 3 (GET_DYNAMIC_PARAMS -> DSM 2): 125 mW scaling & inverted bits 8/9.
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_GET_DYNAMIC_PARAMS);
        params[0x42] = 0x21;
        let dyn_st = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |fn_id, inp, out| {
                assert_eq!(fn_id, NVPCF_DSM_FUNC_GET_DYNAMIC_PARAMS);
                assert_eq!(inp[0..4], [0x21, 0x05, 0x10, 0x1c]);
                out[0..5].copy_from_slice(&[0x21, 0x05, 0x10, 0x1c, 0x01]);
                // common+0 = 200 (25000 mW), common+2 = 80 (10000 mW)
                set::u16(out, 0x05, 200);
                set::u16(out, 0x07, 80);
                // entry0 at 0x15: flags = bit 8 set (so params[0x40]=0, params[0x41]=1)
                set::u32(out, 0x15, 1 << 8);
                set::u16(out, 0x15 + 0x04, 1000); // 125,000 mW
                set::u16(out, 0x15 + 0x06, 120); // 15,000 mW
                set::u16(out, 0x15 + 0x08, 920); // 115,000 mW
                set::u16(out, 0x15 + 0x0c, 800); // 100,000 mW
                Some(0x15 + 0x1c)
            },
        );
        assert_eq!(dyn_st, status::OK);
        assert_eq!(get::u32(&params, 0x14), Some(25_000));
        assert_eq!(get::u32(&params, 0x18), Some(125_000));
        assert_eq!(get::u32(&params, 0x1c), Some(115_000));
        assert_eq!(get::u32(&params, 0x20), Some(100_000));
        assert_eq!(get::u32(&params, 0x24), Some(10_000));
        assert_eq!(get::u32(&params, 0x28), Some(15_000));
        assert_eq!(get::u64(&params, 0x2c), Some(10_000_000));
        assert_eq!(params[0x40], 0);
        assert_eq!(params[0x41], 1);

        // Subfunc 5 (GET_POWER_MODE_INFO -> DSM 8): v0x20 monotonic table + reject non-monotonic.
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_GET_POWER_MODE_INFO);
        let pm_ok = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |fn_id, _, out| {
                assert_eq!(fn_id, NVPCF_DSM_FUNC_GET_POWER_MODE_INFO);
                out[0..4].copy_from_slice(&[0x20, 4, 9, 2]);
                out[4] = 100;
                set::u32(out, 5, 175_000);
                set::u32(out, 9, 1);
                out[13] = 80;
                set::u32(out, 14, 140_000);
                set::u32(out, 18, 2);
                Some(4 + 18)
            },
        );
        assert_eq!(pm_ok, status::OK);
        assert_eq!(get::u32(&params, 0x58), Some(2));
        assert_eq!(params[0x5c], 100);
        assert_eq!(get::u32(&params, 0x5c + 4), Some(175_000));
        assert_eq!(params[0x5c + 0x18], 80);
        assert_eq!(params[0x35c], 1);
        assert_eq!(params[0x35d], 0x20);
        assert_eq!(get::u32(&params, 0x360), Some(1));

        // Reusing params with bValid=1 on an invalid power mode table must clear bValid to 0.
        assert_eq!(get::u32(&params, 0x360), Some(1));
        let pm_bad = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |_, _, out| {
                out[0..4].copy_from_slice(&[0x20, 4, 9, 2]);
                out[4] = 100;
                out[13] = 100; // non-decreasing -> INVALID_STATE
                Some(4 + 18)
            },
        );
        assert_eq!(pm_bad, status::INVALID_STATE);
        assert_eq!(get::u32(&params, 0x360), Some(0));

        // Subfunc 6 (SET_POWER_MODE -> DSM 9): requires CAP_SYS_ADMIN before calling DSM.
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_SET_POWER_MODE);
        set::u32(&mut params, 0x364, 3);
        let set_unpriv = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |_, _, _| panic!("DSM must not be evaluated for unprivileged SET_POWER_MODE"),
        );
        assert_eq!(set_unpriv, status::INSUFFICIENT_PERMISSIONS);

        let set_ok = handle_nvpcf_013b(
            &mut params,
            true,
            true,
            &mut s_in,
            &mut s_out,
            |fn_id, inp, _| {
                assert_eq!(fn_id, NVPCF_DSM_FUNC_SET_POWER_MODE);
                assert_eq!(inp, &[0x10, 0x03, 0x04, 3, 0, 0, 0]);
                Some(7)
            },
        );
        assert_eq!(set_ok, status::OK);
    }

    #[test]
    fn parses_tgp_envelope_and_enforces_all_safety_rails() {
        let mut info = [0u8; LEN_PMGR_PWR_POLICY_GET_INFO];
        info[0x28] = 4; // policyIdxs[0] = slot 4 -> semantic 0x01
        let base = PWR_POLICY_TABLE_OFFSET + 4 * PWR_POLICY_ENTRY_STRIDE;
        set::u32(&mut info, base + 0x08, 35_000); // 35 W min
        set::u32(&mut info, base + 0x0c, 115_000); // 115 W rated
        set::u32(&mut info, base + 0x10, 140_000); // 140 W VBIOS max

        let env = parse_tgp_policy_envelope(&info).expect("valid TGP envelope");
        assert_eq!(env.arb_policy_idx, 0x01);
        assert_eq!(env.table_slot, 4);
        assert_eq!(env.limit_min_mw, 35_000);
        assert_eq!(env.limit_rated_mw, 115_000);
        assert_eq!(env.limit_max_mw, 140_000);

        let mut guard = LaptopTgpGuard::default();

        // Rail 1: disabled by default (allow_override = false) -> Noop.
        assert_eq!(
            guard.plan(false, true, true, 130_000, env),
            LaptopTgpAction::Noop
        );
        // Desktop (!is_mobile) -> Noop.
        assert_eq!(
            guard.plan(true, false, true, 130_000, env),
            LaptopTgpAction::Noop
        );
        // DC/battery (!ac_online) -> strictly refused.
        assert_eq!(
            guard.plan(true, true, false, 130_000, env),
            LaptopTgpAction::Noop
        );

        // Rail 2: on AC with opt-in, clamp above VBIOS max (200W -> 140W) and below min (10W -> 35W).
        assert_eq!(
            guard.plan(true, true, true, 200_000, env),
            LaptopTgpAction::Apply { target_mw: 140_000 }
        );
        assert_eq!(
            guard.plan(true, true, true, 10_000, env),
            LaptopTgpAction::Apply { target_mw: 35_000 }
        );

        // Record original 115W limit and apply 140W.
        guard.record_orig_limit(115_000);
        guard.on_apply_ok(140_000);
        assert_eq!(
            guard.plan(true, true, true, 140_000, env),
            LaptopTgpAction::Noop
        );

        // Rail 3: AC unplugged -> immediate restore to saved 115W!
        assert_eq!(
            guard.plan(true, true, false, 140_000, env),
            LaptopTgpAction::Restore {
                restore_mw: 115_000
            }
        );
        guard.on_restore_ok();
        assert!(!guard.is_active());

        // Rail 4: teardown / suspend restores active override or uncertain write.
        guard.record_orig_limit(115_000);
        guard.on_ambiguous_write();
        assert_eq!(
            guard.plan_teardown(),
            LaptopTgpAction::Restore {
                restore_mw: 115_000
            }
        );

        // Carried-over baseline from an unconfirmed teardown forces Restore FIRST even on AC
        // with opt-in and a nonzero target, then allows Apply after restore confirms.
        let mut carried = LaptopTgpGuard::default();
        carried.restore_carried_baseline(115_000);
        assert!(carried.is_active());
        assert!(carried.has_saved_orig());
        assert!(carried.has_carried_restore());
        assert_eq!(
            carried.plan(true, true, true, 140_000, env),
            LaptopTgpAction::Restore {
                restore_mw: 115_000
            }
        );
        assert_eq!(
            carried.plan(false, true, true, 0, env),
            LaptopTgpAction::Restore {
                restore_mw: 115_000
            }
        );
        assert_eq!(
            carried.plan(true, true, false, 140_000, env),
            LaptopTgpAction::Restore {
                restore_mw: 115_000
            }
        );
        carried.on_restore_ok();
        assert!(!carried.has_carried_restore());
        assert_eq!(
            carried.plan(true, true, true, 140_000, env),
            LaptopTgpAction::Apply { target_mw: 140_000 }
        );

        // Arbiter request/reply codecs.
        let mut arb = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_ARB_INPUT];
        assert!(encode_arb_input_get_req(&mut arb, env.arb_policy_idx));
        assert_eq!(arb[0], 0x01);
        assert_eq!(arb[1], PMGR_LIMIT_CLIENT_IDX_RM);
        set::u32(&mut arb, 4, 115_000);
        assert_eq!(decode_arb_input_mw(&arb), Some(115_000));
        assert!(encode_arb_input_set_req(
            &mut arb,
            env.arb_policy_idx,
            140_000
        ));
        assert_eq!(get::u32(&arb, 4), Some(140_000));
    }

    #[test]
    fn parses_v10_power_mode_table_and_fallback_policy_indices() {
        let mut params = [0u8; LEN_NVPCF_GET_POWER_MODE_INFO_580];
        let mut s_in = [0u8; NVPCF_DSM_SCRATCH_BYTES];
        let mut s_out = [0u8; NVPCF_DSM_SCRATCH_BYTES];
        set::u32(&mut params, 0x10, NVPCF_SUBFUNC_GET_POWER_MODE_INFO);
        let st = handle_nvpcf_013b(
            &mut params,
            true,
            false,
            &mut s_in,
            &mut s_out,
            |_, _, out| {
                out[0..4].copy_from_slice(&[0x10, 4, 17, 2]);
                out[4] = 100;
                set::u32(out, 5, 130_000);
                set::u32(out, 9, 25_000);
                set::u32(out, 13, 15_000);
                set::u32(out, 17, 7);
                out[21] = 75;
                set::u32(out, 22, 95_000);
                Some(4 + 34)
            },
        );
        assert_eq!(st, status::OK);
        assert_eq!(params[0x35c], 0);
        assert_eq!(params[0x35d], 0x10);
        assert_eq!(get::u32(&params, 0x58), Some(2));
        assert_eq!(get::u32(&params, 0x5c + 0x04), Some(130_000));
        assert_eq!(get::u32(&params, 0x5c + 0x08), Some(25_000));
        assert_eq!(get::u32(&params, 0x5c + 0x0c), Some(15_000));
        assert_eq!(get::u32(&params, 0x5c + 0x10), Some(7));

        let mut info = [0u8; LEN_PMGR_PWR_POLICY_GET_INFO];
        info[0x28] = 0xff;
        info[0x2a] = 2;
        info[0x47] = 5;
        let base2 = PWR_POLICY_TABLE_OFFSET + 2 * PWR_POLICY_ENTRY_STRIDE;
        set::u32(&mut info, base2 + 0x08, 45_000);
        set::u32(&mut info, base2 + 0x0c, 100_000);
        set::u32(&mut info, base2 + 0x10, 125_000);
        let env2 = parse_tgp_policy_envelope(&info).expect("policyIdxs[2] fallback");
        assert_eq!(env2.arb_policy_idx, 0x08);
        assert_eq!(env2.table_slot, 2);

        info[0x2a] = 0xff;
        let base5 = PWR_POLICY_TABLE_OFFSET + 5 * PWR_POLICY_ENTRY_STRIDE;
        set::u32(&mut info, base5 + 0x08, 30_000);
        set::u32(&mut info, base5 + 0x0c, 80_000);
        set::u32(&mut info, base5 + 0x10, 95_000);
        let env5 = parse_tgp_policy_envelope(&info).expect("policyIdxMap[3] fallback");
        assert_eq!(env5.arb_policy_idx, 0x03);
        assert_eq!(env5.table_slot, 5);

        // Distinct VBIOS slots must keep their own bounds when parsed together.
        info[0x28] = 4;
        info[0x2a] = 2;
        info[0x47] = 5;
        let base4 = PWR_POLICY_TABLE_OFFSET + 4 * PWR_POLICY_ENTRY_STRIDE;
        set::u32(&mut info, base4 + 0x08, 35_000);
        set::u32(&mut info, base4 + 0x0c, 115_000);
        set::u32(&mut info, base4 + 0x10, 140_000);
        let (envs, count) = parse_tgp_policy_envelopes(&info);
        assert_eq!(count, 3);
        assert_eq!(
            (envs[0].arb_policy_idx, envs[0].limit_max_mw),
            (0x01, 140_000)
        );
        assert_eq!(
            (envs[1].arb_policy_idx, envs[1].limit_max_mw),
            (0x08, 125_000)
        );
        assert_eq!(
            (envs[2].arb_policy_idx, envs[2].limit_max_mw),
            (0x03, 95_000)
        );
    }

    #[test]
    fn readback_proves_external_takeover_rejects_ambiguous_driver_values() {
        let mut guard = LaptopTgpGuard::empty();
        guard.record_orig_limit(100_000);
        guard.on_apply_ok(120_000);

        // Same-value external request cannot be distinguished from our active override.
        assert!(!guard.readback_proves_external_takeover(120_000, 120_000, 110_000));
        // Baseline readback cannot prove external takeover.
        assert!(!guard.readback_proves_external_takeover(100_000, 100_000, 110_000));
        // Distinct external request that did not land (readback still at applied) is not a takeover.
        assert!(!guard.readback_proves_external_takeover(120_000, 125_000, 110_000));
        // Distinct external request that read back identically proves takeover.
        assert!(guard.readback_proves_external_takeover(125_000, 125_000, 110_000));
        // External reset normalized to VBIOS rated limit proves takeover if distinct from driver values.
        assert!(guard.readback_proves_external_takeover(110_000, PMGR_LIMIT_RESET_MW, 110_000));
        assert!(!guard.readback_proves_external_takeover(100_000, PMGR_LIMIT_RESET_MW, 100_000));

        // Ambiguous driver apply target is tracked as a driver candidate, not an external takeover.
        guard.on_ambiguous_apply(130_000);
        assert!(!guard.readback_proves_external_takeover(130_000, 130_000, 110_000));
        assert!(guard.readback_proves_external_takeover(128_000, 128_000, 110_000));

        // Overflowed driver candidate table conservatively refuses takeover classification.
        guard.on_ambiguous_apply(131_000);
        guard.on_ambiguous_apply(132_000);
        guard.on_ambiguous_apply(133_000);
        guard.on_ambiguous_apply(134_000);
        assert!(!guard.readback_proves_external_takeover(128_000, 128_000, 110_000));
    }

    #[test]
    fn select_tgp_policy_envelope_tries_all_candidates_past_invalid_state() {
        let envs = [
            TgpPolicyEnvelope {
                arb_policy_idx: 0x08,
                table_slot: 2,
                limit_min_mw: 5_000,
                limit_rated_mw: 115_000,
                limit_max_mw: 140_000,
            },
            TgpPolicyEnvelope {
                arb_policy_idx: 0x03,
                table_slot: 2,
                limit_min_mw: 5_000,
                limit_rated_mw: 115_000,
                limit_max_mw: 140_000,
            },
        ];

        // Candidate 0 returns NV_ERR_INVALID_STATE (0x40), candidate 1 succeeds.
        let mut tried = [0u8; 2];
        let mut n = 0usize;
        let out = select_tgp_policy_envelope(&envs, |idx| {
            tried[n] = idx;
            n += 1;
            if idx == 0x08 {
                Err((0x40, false))
            } else {
                Ok(())
            }
        });
        assert_eq!(n, 2);
        assert_eq!(tried, [0x08, 0x03]);
        assert_eq!(out, TgpProbeOutcome::Ready(envs[1]));

        // Both candidates return 0x40 -> tries both, reports TransientError(0x40).
        let mut count = 0usize;
        let out_err = select_tgp_policy_envelope(&envs, |_| {
            count += 1;
            Err((0x40, false))
        });
        assert_eq!(count, 2);
        assert_eq!(
            out_err,
            TgpProbeOutcome::TransientError { last_status: 0x40 }
        );

        // Candidate 0 returns 0x40 and candidate 1 returns 0x65 -> reports last nonzero 0x65.
        let out_last_nz = select_tgp_policy_envelope(&envs, |idx| {
            if idx == 0x08 {
                Err((0x40, false))
            } else {
                Err((0x65, false))
            }
        });
        assert_eq!(
            out_last_nz,
            TgpProbeOutcome::TransientError { last_status: 0x65 }
        );

        // Candidate 0 returns 0 (incomplete reply transient) and candidate 1 returns 0x65 -> 0x65.
        let out_zero_then_nz = select_tgp_policy_envelope(&envs, |idx| {
            if idx == 0x08 {
                Err((0, false))
            } else {
                Err((0x65, false))
            }
        });
        assert_eq!(
            out_zero_then_nz,
            TgpProbeOutcome::TransientError { last_status: 0x65 }
        );

        // Candidate 0 returns 0x65 and candidate 1 returns 0 (incomplete reply) -> keeps 0x65.
        let out_nz_then_zero = select_tgp_policy_envelope(&envs, |idx| {
            if idx == 0x08 {
                Err((0x65, false))
            } else {
                Err((0, false))
            }
        });
        assert_eq!(
            out_nz_then_zero,
            TgpProbeOutcome::TransientError { last_status: 0x65 }
        );

        // All permanent unsupported -> Unsupported with first permanent status.
        let out_perm = select_tgp_policy_envelope(&envs, |_| Err((0x56, true)));
        assert_eq!(out_perm, TgpProbeOutcome::Unsupported { last_status: 0x56 });

        // Empty slice -> Unsupported(0).
        assert_eq!(
            select_tgp_policy_envelope(&[], |_| Ok(())),
            TgpProbeOutcome::Unsupported { last_status: 0 }
        );
    }

    #[test]
    fn classify_laptop_tgp_status_distinguishes_applied_failed_and_unsupported() {
        let base = LaptopTgpStatusInput {
            allow_override: true,
            is_mobile: true,
            ac_online: true,
            raw_target_mw: 80_000,
            ..LaptopTgpStatusInput::default()
        };
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                allow_override: false,
                ..base
            }),
            (LAPTOP_TGP_STATUS_UNSET, 0, 0)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                is_mobile: false,
                ..base
            }),
            (LAPTOP_TGP_STATUS_NON_MOBILE, 0, 0)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 80_000,
                ..base
            }),
            (LAPTOP_TGP_STATUS_APPLIED, 80_000, 0)
        );
        // Uncertain write after a prior confirmed apply must NOT claim APPLIED.
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 80_000,
                uncertain: true,
                pending_retry: true,
                last_status: 0x65,
                ..base
            }),
            (LAPTOP_TGP_STATUS_PENDING, 0, 0x65)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 80_000,
                uncertain: true,
                retries_exhausted: true,
                last_status: 0x65,
                ..base
            }),
            (LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x65)
        );
        // Unconfirmed restore recovery must report RESTORE_PENDING even on battery, default, or disabled.
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 80_000,
                ac_online: false,
                restore_pending: true,
                last_status: 0x65,
                ..base
            }),
            (LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, 0x65)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                allow_override: false,
                restore_pending: true,
                last_status: 0x40,
                ..base
            }),
            (LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, 0x40)
        );
        // External-write reconciliation stays PENDING (with active_mw=0 since firmware state is
        // unconfirmed) even if apply retries are exhausted or apply was permanently blocked,
        // while restore_pending still takes priority over it.
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 80_000,
                retries_exhausted: true,
                unsupported: true,
                ext_reconcile_pending: true,
                last_status: 0x65,
                ..base
            }),
            (LAPTOP_TGP_STATUS_PENDING, 0, 0x65)
        );
        // Failed replacement target preserves a still-confirmed previous applied_mw, while an
        // uncertain guard drops applied_mw so stale values are never reported as active.
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 125_000,
                retries_exhausted: true,
                last_status: 0x40,
                ..base
            }),
            (LAPTOP_TGP_STATUS_NOT_APPLIED, 125_000, 0x40)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 125_000,
                uncertain: true,
                retries_exhausted: true,
                last_status: 0x40,
                ..base
            }),
            (LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x40)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                applied_mw: 125_000,
                unsupported: true,
                last_status: 0x56,
                ..base
            }),
            (LAPTOP_TGP_STATUS_UNSUPPORTED, 125_000, 0x56)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                restore_pending: true,
                ext_reconcile_pending: true,
                last_status: 0x65,
                ..base
            }),
            (LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, 0x65)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                retries_exhausted: true,
                last_status: 0x40,
                ..base
            }),
            (LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x40)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                unsupported: true,
                last_status: 0x56,
                ..base
            }),
            (LAPTOP_TGP_STATUS_UNSUPPORTED, 0, 0x56)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                pending_retry: true,
                last_status: 0x40,
                ..base
            }),
            (LAPTOP_TGP_STATUS_PENDING, 0, 0x40)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                yielded_to_external: true,
                ..base
            }),
            (LAPTOP_TGP_STATUS_YIELDED, 0, 0)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                ac_online: false,
                ..base
            }),
            (LAPTOP_TGP_STATUS_DC_INACTIVE, 0, 0)
        );
        assert_eq!(
            classify_laptop_tgp_status(LaptopTgpStatusInput {
                raw_target_mw: 0,
                ..base
            }),
            (LAPTOP_TGP_STATUS_DEFAULT, 0, 0)
        );
    }
}
