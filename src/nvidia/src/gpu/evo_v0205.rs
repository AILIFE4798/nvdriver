//! Pre-GSP EVO v02_05 (`0x9570` / `Maxwell2`, `Pascal`) display topology, live PMGR I2C
//! EDID probing, and `NV0073` (`DispCommon`) RM control dispatch.
//!
//! All `NV0073` command layouts and DCB 4.x / PMGR I2C rules match stock 580.178.04
//! (`nv-kernel.o_binary` & `nv-modeset-kernel.o_binary`).

use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::display::display_channels::{
    ctrl, DispSystemCapsFlags, Nv0073DfpGetInfoParams, Nv0073GetConnectorDataParams,
    Nv0073GetEdidV2Header, Nv0073GetNumHeadsParams, Nv0073GetSupportedDisplaysParams,
    Nv0073GetSupportedParams, Nv0073OrGetInfoParams, Nv0073SpecificGetTypeParams,
    Nv0073SpecificSetHdmiEnableParams, NV_ERR_INVALID_ARGUMENT, NV_ERR_NOT_SUPPORTED, NV_OK,
};
use crate::gpu::display::DisplayProfile;
use crate::gpu::display_outputs::{BoardDisplayInfo, DisplayOutput, MAX_BOARD_OUTPUTS};
use crate::gpu::legacy_hal::chip::ChipId;
use crate::gpu::pmgr_i2c::{self, EDID_BLOCK_BYTES, PMGR_I2C_MAX_PORTS};
use crate::gpu::pmu_i2c;
use crate::gpu::registers::RegisterIo;
use crate::le::idx;
use crate::mmu::vram::legacy_vram_window;
use crate::uvm::status::INVALID_LIMIT;

/// `NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS` (`0x0073011e`, 8 bytes).
pub const NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS: u32 = 0x0073_011e;
/// `NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER` (`0x00730295`, 20 bytes).
pub const NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER: u32 = 0x0073_0295;
/// `NV0073_CTRL_CMD_DFP_ASSIGN_SOR` (`0x00731152`, 80 bytes).
pub const NV0073_CTRL_CMD_DFP_ASSIGN_SOR: u32 = 0x0073_1152;

/// Maximum cached EDID payload per output (base block + up to 1 CTA-861 extension = 256 bytes).
pub const MAX_CACHED_EDID_BYTES: usize = 256;

const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Validates a 128-byte EDID 1.x base block (standard 8-byte header and mod-256 checksum).
pub fn validate_edid_block0(block: &[u8]) -> bool {
    if block.len() < EDID_BLOCK_BYTES {
        return false;
    }
    if !idx::eq(&block[..8], &EDID_HEADER) {
        return false;
    }
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < EDID_BLOCK_BYTES {
        sum = sum.wrapping_add(block[i]);
        i += 1;
    }
    sum == 0
}

/// Returns `true` if a validated EDID block 0 belongs to `out` (digital video input bit 7 of
/// byte 20 distinguishes DVI-D/HDMI/DP digital DFPs from analog CRT on shared DVI-I DDC buses).
pub fn edid_matches_output(out: &DisplayOutput, edid_block0: &[u8]) -> bool {
    if !validate_edid_block0(edid_block0) {
        return false;
    }
    let is_digital = (edid_block0[20] & 0x80) != 0;
    if out.is_crt() {
        !is_digital
    } else if out.is_tmds() || out.is_dp() || out.is_lvds() {
        is_digital
    } else {
        false
    }
}

#[derive(Clone, Copy, Debug)]
struct CachedEdidSlot {
    len: u16,
    data: [u8; MAX_CACHED_EDID_BYTES],
}

impl CachedEdidSlot {
    const fn empty() -> Self {
        Self {
            len: 0,
            data: [0; MAX_CACHED_EDID_BYTES],
        }
    }
}

/// Zero-allocation pre-GSP display topology & live DDC/EDID state for `NV0073` controls.
pub struct PreGspDisplayTopology {
    pub initialized: bool,
    pub gpu_id: u32,
    pub family: ArchFamily,
    pub num_heads: u32,
    pub active_head_mask: u32,
    pub head_dpy: [u32; 4],
    pub head_pending_detach_dpy: [u32; 4],
    pub board: BoardDisplayInfo,
    pub connected_mask: u32,
    pub active_mask: u32,
    pub pending_detach_mask: u32,
    pub hdmi_enabled_mask: u32,
    pub sor_assign: [u32; 4],
    /// Pascal GOP takeover: native DP outputs (bit per output) the UEFI GOP left lit. They are
    /// advertised and reported connected without an AUX probe; the kernel drives them in place
    /// on the GOP's head, link and mode.
    pub gop_dp_mask: u32,
    /// Pascal GOP takeover: SORs the GOP drives (`GopTakeover::sors`). `DFP_ASSIGN_SOR` gives
    /// them to no other display.
    pub gop_sor_mask: u32,
    edids: [CachedEdidSlot; MAX_BOARD_OUTPUTS],
    probe_buf: [u8; MAX_CACHED_EDID_BYTES],
}

impl PreGspDisplayTopology {
    pub const fn empty() -> Self {
        Self {
            initialized: false,
            gpu_id: 0,
            family: ArchFamily::Maxwell2,
            num_heads: 0,
            active_head_mask: 0,
            head_dpy: [0; 4],
            head_pending_detach_dpy: [0; 4],
            board: BoardDisplayInfo::empty(),
            connected_mask: 0,
            active_mask: 0,
            pending_detach_mask: 0,
            hdmi_enabled_mask: 0,
            sor_assign: [0; 4],
            gop_dp_mask: 0,
            gop_sor_mask: 0,
            edids: [CachedEdidSlot::empty(); MAX_BOARD_OUTPUTS],
            probe_buf: [0; MAX_CACHED_EDID_BYTES],
        }
    }

    /// Resets all topology and cached EDID state in place without placing a large temporary on stack.
    #[inline(never)]
    pub fn reset(&mut self) {
        self.initialized = false;
        self.gpu_id = 0;
        self.family = ArchFamily::Maxwell2;
        self.num_heads = 0;
        self.active_head_mask = 0;
        let mut h = 0usize;
        while h < self.head_dpy.len() {
            self.head_dpy[h] = 0;
            self.head_pending_detach_dpy[h] = 0;
            h += 1;
        }
        self.board.reset_empty();
        self.connected_mask = 0;
        self.active_mask = 0;
        self.pending_detach_mask = 0;
        self.hdmi_enabled_mask = 0;
        self.gop_dp_mask = 0;
        self.gop_sor_mask = 0;
        let mut s = 0usize;
        while s < self.sor_assign.len() {
            self.sor_assign[s] = 0;
            s += 1;
        }
        let mut i = 0usize;
        while i < MAX_BOARD_OUTPUTS {
            self.edids[i].len = 0;
            idx::zero(&mut self.edids[i].data);
            i += 1;
        }
    }

    /// Marks topology active after `self.board` has been populated from PROM DCB 4.x.
    pub fn finalize_init(&mut self, gpu_id: u32, family: ArchFamily, num_heads: u32) {
        let heads = num_heads.min(4);
        self.gpu_id = gpu_id;
        self.family = family;
        self.num_heads = heads;
        self.active_head_mask = 0;
        let mut h = 0usize;
        while h < self.head_dpy.len() {
            self.head_dpy[h] = 0;
            self.head_pending_detach_dpy[h] = 0;
            h += 1;
        }
        self.connected_mask = 0;
        self.active_mask = 0;
        self.pending_detach_mask = 0;
        self.hdmi_enabled_mask = 0;
        let mut s = 0usize;
        while s < 4 {
            self.sor_assign[s] = 0;
            s += 1;
        }
        self.initialized = true;
    }

    fn recompute_head_masks(&mut self) {
        let mut head_mask = 0u32;
        let mut disp_mask = 0u32;
        let mut pending_mask = 0u32;
        let mut i = 0usize;
        while i < self.head_dpy.len() {
            if self.head_dpy[i] != 0 {
                head_mask |= 1u32 << i;
                disp_mask |= self.head_dpy[i];
            }
            pending_mask |= self.head_pending_detach_dpy[i];
            i += 1;
        }
        self.active_head_mask = head_mask;
        self.active_mask = disp_mask;
        self.pending_detach_mask = pending_mask;
    }

    /// Frees each SOR whose owner display is in `dpy_mask` and no head actively or
    /// pending-detach owns any more (`dpy_mask` may hold several displays, see
    /// `clear_head_active_keep_attempted_sor`).
    fn release_unowned_sor(&mut self, dpy_mask: u32) {
        let owned_mask = self.active_mask | self.pending_detach_mask;
        let mut s = 0usize;
        while s < self.sor_assign.len() {
            let owner = self.sor_assign[s];
            if owner != 0 && (dpy_mask & owner) == owner && (owned_mask & owner) == 0 {
                self.sor_assign[s] = 0;
            }
            s += 1;
        }
    }

    /// Updates active display/head tracking after an EVO head enable or detach completes.
    /// Releases SOR ownership when a head detaches (including after a failed in-place enable
    /// whose display identity was retained in `head_pending_detach_dpy`) and no other head
    /// actively or pending-detach owns that display.
    pub fn set_head_active(&mut self, head: u32, dpy_id: u32, active: bool) {
        let h = head as usize;
        if h >= self.head_dpy.len() {
            return;
        }
        let prev_dpy = self.head_dpy[h];
        let prev_pending = self.head_pending_detach_dpy[h];
        self.head_dpy[h] = if active { dpy_id } else { 0 };
        self.head_pending_detach_dpy[h] = 0;
        self.recompute_head_masks();
        self.release_unowned_sor(prev_dpy);
        self.release_unowned_sor(prev_pending);
    }

    /// Marks `head` inactive in `active_head_mask` / `active_mask` while retaining its
    /// display identity in `head_pending_detach_dpy` / `pending_detach_mask` so `GET_ACTIVE`
    /// agrees with KMS, `DFP_ASSIGN_SOR` keeps the head's SOR reserved against reuse, and
    /// a subsequent confirmed detach releases that SOR cleanly.
    ///
    /// For an enable that failed after its update was submitted: the head's active display, the attempted one and any display already pending detach on it
    /// all stay pending detach (OR-ed), so every SOR the head may still have armed stays reserved
    /// until a confirmed detach releases them together (`attempted_dpy` 0: nothing to add).
    pub fn clear_head_active_keep_attempted_sor(&mut self, head: u32, attempted_dpy: u32) {
        let h = head as usize;
        if h >= self.head_dpy.len() {
            return;
        }
        self.head_pending_detach_dpy[h] |= self.head_dpy[h] | attempted_dpy;
        self.head_dpy[h] = 0;
        self.recompute_head_masks();
    }

    /// Returns `true` when the board's DCB version supports the SOR crossbar (`0x41`, `_nv000055rm`).
    #[inline]
    pub const fn has_sor_crossbar(&self) -> bool {
        self.board.outputs.dcb_version == 0x41
    }

    /// Returns the bitmask of all physical connector outputs (excluding virtual WFD writeback).
    pub fn physical_display_mask(&self) -> u32 {
        self.board.supported_display_mask()
    }

    /// Returns the bitmask of physical outputs supported by the pre-GSP PMGR I2C/TMDS path.
    /// Only TMDS outputs (DVI/HDMI and TMDS siblings of DP++) are advertised so KMS never
    /// exposes native DP, analog CRT/DAC, LVDS, or WFD outputs that EVO TMDS modeset rejects.
    /// On Pascal, the native DP outputs a GOP takeover found lit (`gop_dp_mask`) are added.
    pub fn supported_display_mask(&self) -> u32 {
        let pascal = matches!(self.family, ArchFamily::Pascal);
        let mut mask = 0u32;
        let mut i = 0usize;
        while i < self.board.outputs.output_count() && i < 32 {
            if let Some(out) = self.board.outputs.get(i) {
                let id = self.board.display_id_for_output(i).unwrap_or(0);
                let gop = pascal && self.gop_dp_mask & id != 0;
                if out.is_tmds() || (gop && out.is_dp()) {
                    mask |= id;
                }
            }
            i += 1;
        }
        mask
    }

    /// Returns the cached EDID bytes for output `idx`, if present.
    pub fn cached_edid(&self, idx: usize) -> Option<&[u8]> {
        let slot = self.edids.get(idx)?;
        let len = usize::from(slot.len);
        if (EDID_BLOCK_BYTES..=MAX_CACHED_EDID_BYTES).contains(&len) {
            Some(&slot.data[..len])
        } else {
            None
        }
    }

    /// Pascal GOP takeover: the display ID of the native DP output the GOP lit. The
    /// DCB OR mask names a GOP SOR the GOP armed for DP (`GopTakeover::dp_sors`), and the
    /// output's CCB AUX pad is the pad macro the GOP routed to its SOR (`GopTakeover::pad`).
    /// A DP output whose TMDS sibling (same SOR and AUX pad) is what the GOP armed does not
    /// match. 0 without exactly one match.
    pub fn gop_dp_outputs(&self, gop: &GopTakeover) -> u32 {
        if gop.pad == 0 || gop.dp_sors == 0 {
            return 0;
        }
        let mut mask = 0u32;
        let mut i = 0usize;
        while i < self.board.outputs.output_count() && i < 32 {
            if let Some(out) = self.board.outputs.get(i) {
                if out.is_dp()
                    && u32::from(out.entry.or_mask) & gop.dp_sors != 0
                    && self.board.aux_port_for_output(i).map(u32::from) == Some(gop.pad - 1)
                {
                    mask |= self.board.display_id_for_output(i).unwrap_or(0);
                }
            }
            i += 1;
        }
        if mask.count_ones() == 1 {
            mask
        } else {
            0
        }
    }

    /// Hybrid (DP AUX / I2C) pad index for PMGR I2C `port`: the CCB entry driving `port`
    /// with AUX access (`access_type == 6`) and a valid AUX channel.
    fn hybrid_pad_for_i2c_port(&self, port: u32) -> Option<u32> {
        let mut i = 0usize;
        while i < self.board.i2c_ports.len() {
            if let Some(e) = self.board.i2c_ports[i] {
                if u32::from(e.write_port) == port && e.access_type == 6 && e.aux_channel < 16 {
                    return Some(u32::from(e.aux_channel));
                }
            }
            i += 1;
        }
        None
    }

    /// Probes live PMGR DDC I2C for every queried physical display bit in `query_mask`,
    /// deduplicating reads per physical PMGR I2C port (`0..10`) so shared-connector pairs
    /// (e.g., DVI-I TMDS + CRT or DP++ DP + TMDS) only issue one DDC transfer per port.
    #[inline(never)]
    pub fn probe_connect_state<R: RegisterIo, D: FnMut(u32)>(
        &mut self,
        regs: &mut R,
        delay_us: &mut D,
        query_mask: u32,
    ) -> u32 {
        let sup_mask = self.supported_display_mask();
        let target_mask = query_mask & sup_mask;
        if target_mask == 0 {
            return 0;
        }

        let mut port_edid_len = [0u16; PMGR_I2C_MAX_PORTS as usize];
        let mut updated_mask = target_mask;
        let mut connected_all = 0u32;

        // Probe one physical PMGR port at a time using `self.probe_buf` in `.bss`.
        let mut port = 0u32;
        while port < PMGR_I2C_MAX_PORTS {
            let mut port_needed = false;
            let mut i = 0usize;
            while i < self.board.outputs.output_count() && i < 32 {
                if target_mask & self.board.display_id_for_output(i).unwrap_or(0) != 0
                    && self.board.pmgr_i2c_port_for_output(i) == Some(port as u8)
                {
                    if let Some(out) = self.board.outputs.get(i) {
                        if !out.is_dp() {
                            port_needed = true;
                            break;
                        }
                    }
                }
                i += 1;
            }
            if port_needed {
                idx::zero(&mut self.probe_buf);
                // Pascal DP++ connectors: the DDC lines are the AUX pair of a hybrid pad, which
                // must be powered and switched to I2C mode around the transfer (stock 580.196.07
                // P400 trace: pad+0xc bit0 0, 0x23a2 -> 0x23a3 -> 0xe3a1, DDC on the CCB I2C port,
                // 0xe3a0 -> 0x23a2, pad+0xc bit0 1; pad = CCB AUX channel, regs 0xd970 + pad*0x50).
                let pad = if matches!(self.family, ArchFamily::Pascal) {
                    self.hybrid_pad_for_i2c_port(port)
                } else {
                    None
                };
                if let Some(pad) = pad {
                    hybrid_pad_set_i2c(regs, pad, &mut *delay_us);
                }
                let ok = match pmgr_i2c::snapshot_port(regs, port) {
                    Ok(snap) if snap.lines_idle_high() => {
                        match pmgr_i2c::i2c_read_edid(
                            regs,
                            port,
                            &mut self.probe_buf,
                            &mut *delay_us,
                        ) {
                            Ok(n)
                                if n >= EDID_BLOCK_BYTES
                                    && validate_edid_block0(&self.probe_buf) =>
                            {
                                port_edid_len[port as usize] = n.min(MAX_CACHED_EDID_BYTES) as u16;
                                true
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                };
                if let Some(pad) = pad {
                    hybrid_pad_set_aux(regs, pad);
                }

                // Update every physical output sharing this DDC port so sibling outputs
                // (e.g. DVI-I CRT vs TMDS) never retain stale EDID/connect state when a sink
                // changes, while only marking outputs in `sup_mask` connected. A native DP
                // output the GOP lit is not one of them: its state is fixed (below), whatever
                // its TMDS sibling's DDC read returned.
                let mut out_idx = 0usize;
                while out_idx < self.board.outputs.output_count() && out_idx < 32 {
                    let bit = self.board.display_id_for_output(out_idx).unwrap_or(0);
                    let gop_dp = matches!(self.family, ArchFamily::Pascal)
                        && (self.gop_dp_mask & bit) != 0
                        && self.board.outputs.get(out_idx).is_some_and(|o| o.is_dp());
                    if !gop_dp && self.board.pmgr_i2c_port_for_output(out_idx) == Some(port as u8) {
                        updated_mask |= bit;
                        if (sup_mask & bit) != 0 {
                            if let Some(out) = self.board.outputs.get(out_idx) {
                                if ok && edid_matches_output(&out, &self.probe_buf) {
                                    let copy_len = usize::from(port_edid_len[port as usize]);
                                    idx::zero(&mut self.edids[out_idx].data);
                                    idx::copy(
                                        &mut self.edids[out_idx].data[..copy_len],
                                        &self.probe_buf[..copy_len],
                                    );
                                    self.edids[out_idx].len = copy_len as u16;
                                    connected_all |= bit;
                                } else {
                                    self.edids[out_idx].len = 0;
                                }
                            }
                        } else {
                            self.edids[out_idx].len = 0;
                        }
                    }
                    out_idx += 1;
                }
            }
            port += 1;
        }

        // Pascal native DP outputs the GOP lit: connected, with no AUX traffic on their live
        // link and no EDID (the kernel offers only the GOP's mode on them).
        if matches!(self.family, ArchFamily::Pascal) {
            let mut out_idx = 0usize;
            while out_idx < self.board.outputs.output_count() && out_idx < 32 {
                let bit = self.board.display_id_for_output(out_idx).unwrap_or(0);
                if let Some(out) = self.board.outputs.get(out_idx) {
                    if (target_mask & bit) != 0 && out.is_dp() && (self.gop_dp_mask & bit) != 0 {
                        updated_mask |= bit;
                        self.edids[out_idx].len = 0;
                        connected_all |= bit;
                    }
                }
                out_idx += 1;
            }
        }

        // Update all probed bits (including shared-port siblings) in cached `connected_mask`.
        self.connected_mask = (self.connected_mask & !updated_mask) | connected_all;
        connected_all & target_mask
    }

    /// Dispatches `NV0073` (`DispCommon`) RM controls backed by live pre-GSP VBIOS DCB and PMGR I2C.
    #[inline(never)]
    pub fn handle_nv0073_ctrl<R: RegisterIo, D: FnMut(u32)>(
        &mut self,
        cmd: u32,
        params: &mut [u8],
        regs: Option<&mut R>,
        delay_us: &mut D,
    ) -> Option<u32> {
        if !self.initialized || (cmd >> 16) != 0x0073 {
            return None;
        }
        let sup_mask = self.supported_display_mask();
        match cmd {
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CAPS_V2 => {
                if params.len() < 2 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let caps = DispSystemCapsFlags {
                    cap_b0_bit0: true,
                    cap_b0_bit4: true,
                    cap_b0_bit6: true,
                    cap_b0_bit7: true,
                    cap_b1_bit0: true,
                    cap_b1_bit1: true,
                    cap_b1_bit2: true,
                    cap_b1_bit3: self.has_sor_crossbar(), // OBJDISP +0x1916 CROSS_BAR_SUPPORTED (DCB 0x41 only)
                    cap_b1_bit4: true,
                    cap_b1_bit5: true,
                    cap_b1_bit6_inverted: false,
                }
                .pack();
                params[0] = caps[0];
                params[1] = caps[1];
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS => {
                if params.len() < core::mem::size_of::<Nv0073GetNumHeadsParams>() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let flags = idx::u32(params, 4);
                let num = DisplayProfile::count_heads(
                    self.num_heads,
                    self.active_head_mask,
                    (flags & 1) != 0,
                );
                idx::put_u32(params, 8, num);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_DISPLAYS => {
                if params.len() < core::mem::size_of::<Nv0073GetSupportedDisplaysParams>() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                if idx::u32(params, 0) != 0 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                idx::put_u32(params, 4, sup_mask);
                idx::put_u32(params, 8, self.board.ddc_display_mask() & sup_mask);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED => {
                if params.len() < core::mem::size_of::<Nv0073GetSupportedParams>() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                idx::put_u32(params, 4, sup_mask);
                idx::put_u32(params, 8, self.board.ddc_display_mask() & sup_mask);
                Some(NV_OK)
            }
            NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS => {
                if params.len() < 8 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                // DCB bit 22 is "boot device removed" and unused by stock DCB code (`_nv021843rm`);
                // report currently active supported displays rather than DCB bit 22.
                idx::put_u32(params, 4, self.active_mask & sup_mask);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE => {
                if params.len() < 16 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let queried = idx::u32(params, 8);
                let connected = if let Some(io) = regs {
                    self.probe_connect_state(io, delay_us, queried)
                } else {
                    queried & self.connected_mask
                };
                idx::put_u32(params, 8, connected);
                idx::put_u32(params, 0x0c, 0);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE => {
                let min_len =
                    crate::rmapi::abi::system_get_active_param_size(crate::rmapi::abi::current())
                        as usize;
                if params.len() < min_len {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                idx::put_u32(params, 0x0c, self.active_mask);
                if params.len() >= 20 {
                    idx::put_u32(params, 0x10, 0);
                }
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_TYPE => {
                if params.len() < core::mem::size_of::<Nv0073SpecificGetTypeParams>() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let display_id = idx::u32(params, 4);
                let Some((_, out)) = self.board.output_for_dpy_id(display_id) else {
                    idx::put_u32(params, 8, 0);
                    return Some(NV_ERR_INVALID_ARGUMENT);
                };
                if out.is_wfd() {
                    idx::put_u32(params, 8, 0);
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let disp_type = if out.is_crt() { 1u32 } else { 2u32 };
                idx::put_u32(params, 8, disp_type);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA => {
                let sz = core::mem::size_of::<Nv0073GetConnectorDataParams>();
                if params.len() < sz {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let sub_device = idx::u32(params, 0);
                let display_id = idx::u32(params, 4);
                idx::zero(&mut params[..sz]);
                idx::put_u32(params, 0, sub_device);
                idx::put_u32(params, 4, display_id);
                let Some((_, out)) = self.board.output_for_dpy_id(display_id) else {
                    return Some(NV_OK);
                };
                if out.is_wfd() {
                    return Some(NV_OK);
                }
                idx::put_u32(params, 0x10, 1); // count
                idx::put_u32(params, 0x14, u32::from(out.entry.connector_index));
                let (conn_type, loc) = match out.connector {
                    Some(c) => (u32::from(c.connector_type), u32::from(c.location)),
                    None => (if out.is_crt() { 0x00 } else { 0x31 }, 0),
                };
                idx::put_u32(params, 0x18, conn_type);
                idx::put_u32(params, 0x1c, loc);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 => {
                let hdr_sz = core::mem::size_of::<Nv0073GetEdidV2Header>();
                if params.len() < hdr_sz {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let display_id = idx::u32(params, 4);
                if Nv0073GetEdidV2Header::validate_single_display_id(display_id).is_err() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let Some((out_idx, _)) = self.board.output_for_dpy_id(display_id) else {
                    idx::put_u32(params, 8, 0);
                    return Some(NV_ERR_NOT_SUPPORTED);
                };
                if self.edids[out_idx].len == 0 {
                    if let Some(io) = regs {
                        let _ = self.probe_connect_state(io, delay_us, display_id);
                    }
                }
                let Some(edid) = self.cached_edid(out_idx) else {
                    idx::put_u32(params, 8, 0);
                    return Some(NV_ERR_NOT_SUPPORTED);
                };
                let buf_cap = params.len().saturating_sub(hdr_sz);
                let req_size = idx::u32(params, 8) as usize;
                let avail = if req_size > 0 {
                    buf_cap.min(req_size)
                } else {
                    buf_cap
                };
                let copy_len = edid.len().min(avail);
                idx::copy(&mut params[hdr_sz..hdr_sz + copy_len], &edid[..copy_len]);
                idx::put_u32(params, 8, copy_len as u32);
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO => {
                let sz = core::mem::size_of::<Nv0073OrGetInfoParams>();
                if params.len() < sz {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let sub_device = idx::u32(params, 0);
                let display_id = idx::u32(params, 4);
                let Some((out_idx, out)) = self.board.output_for_dpy_id(display_id) else {
                    return Some(NV_ERR_NOT_SUPPORTED);
                };
                if out.is_wfd() {
                    return Some(NV_ERR_NOT_SUPPORTED);
                }
                idx::zero(&mut params[..sz]);
                idx::put_u32(params, 0, sub_device);
                idx::put_u32(params, 4, display_id);
                let mut assigned_sor = None;
                let mut s = 0usize;
                while s < self.sor_assign.len() {
                    if self.sor_assign[s] == display_id {
                        assigned_sor = Some(s as u32);
                        break;
                    }
                    s += 1;
                }
                let or_index = if let Some(sor) = assigned_sor {
                    sor
                } else if out.entry.or_mask != 0 {
                    out.entry.or_mask.trailing_zeros()
                } else {
                    0
                };
                let or_type = if out.is_crt() { 1u32 } else { 2u32 }; // 1=DAC, 2=SOR
                let proto = self.board.or_protocol_for_output(out_idx);
                idx::put_u32(params, 0x08, or_index);
                idx::put_u32(params, 0x0c, or_type);
                idx::put_u32(params, 0x10, proto);
                idx::put_u32(params, 0x14, 3); // dither type: off
                idx::put_u32(params, 0x18, 0xffff_ffff); // dither algo: unknown
                idx::put_u32(params, 0x1c, 0); // location: chip
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_DFP_GET_INFO => {
                let sz = core::mem::size_of::<Nv0073DfpGetInfoParams>();
                if params.len() < sz {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let sub_device = idx::u32(params, 0);
                let display_id = idx::u32(params, 4);
                idx::zero(&mut params[..sz]);
                idx::put_u32(params, 0, sub_device);
                idx::put_u32(params, 4, display_id);
                let Some((_, out)) = self.board.output_for_dpy_id(display_id) else {
                    return Some(NV_OK);
                };
                if out.is_crt() || out.is_wfd() {
                    return Some(NV_OK);
                }
                let mut flags = ctrl::NV0073_CTRL_DFP_FLAGS_LANE_SINGLE
                    | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR422_CAPABLE
                    | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR444_CAPABLE;
                if out.entry.sor_link_mask == 3 {
                    // NV0073_CTRL_DFP_FLAGS_LINK_DUAL (2 << 20)
                    flags |= 2u32 << 20;
                } else {
                    flags |= ctrl::NV0073_CTRL_DFP_FLAGS_LINK_SINGLE;
                }
                if out.is_tmds() {
                    flags |= ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_CAPABLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_ALLOWED;
                }
                idx::put_u32(params, 8, flags);
                Some(NV_OK)
            }
            NV0073_CTRL_CMD_DFP_ASSIGN_SOR => {
                if params.len() < 80 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let display_id = idx::u32(params, 4);
                // `_nv025237rm`: `sorExcludeMask` is a u8 at +0x08; zero both lists and
                // `reservedSorMask` (+0x48) up front.
                let exclude_mask = u32::from(params[8]) & 0x0f;
                idx::zero(&mut params[0x0c..80]);

                if display_id == 0 {
                    let mut s = 0usize;
                    while s < 4 {
                        let dpy = self.sor_assign[s];
                        // Populate both `sorAssignList` (+0x18) and `sorAssignListWithTag` (+0x28).
                        idx::put_u32(params, 0x18 + s * 4, dpy);
                        let off = 0x28 + s * 8;
                        idx::put_u32(params, off, dpy);
                        idx::put_u32(params, off + 4, u32::from(dpy != 0));
                        s += 1;
                    }
                    return Some(NV_OK);
                }
                if !self.has_sor_crossbar() {
                    return Some(NV_ERR_NOT_SUPPORTED);
                }
                let Some((_, out)) = self.board.output_for_dpy_id(display_id) else {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                };
                if out.is_crt() || out.is_wfd() || out.entry.or_mask == 0 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                // Pascal GOP takeover: the GOP's SORs keep driving what the GOP lit; no other
                // display gets one (a free SOR is still chosen where there is one).
                let exclude_mask = if display_id & self.gop_dp_mask != 0 {
                    exclude_mask
                } else {
                    exclude_mask | (self.gop_sor_mask & 0x0f)
                };
                // Build bitmask of SORs currently owned by another active or pending-detach display.
                let reserved_mask = self.active_mask | self.pending_detach_mask;
                let mut busy_sor_mask = 0u32;
                let mut existing_sor = None;
                let mut s = 0usize;
                while s < 4 {
                    let owner = self.sor_assign[s];
                    if owner == display_id {
                        existing_sor = Some(s);
                    } else if owner != 0 && (reserved_mask & owner) != 0 {
                        busy_sor_mask |= 1u32 << s;
                    }
                    s += 1;
                }
                // Keep existing SOR if still allowed; otherwise prefer DCB `or_mask` bit first,
                // then any free crossbar SOR 0..4 not excluded or owned by another active head.
                let free_mask = 0x0f & !exclude_mask & !busy_sor_mask;
                let chosen = if let Some(s) = existing_sor {
                    if (exclude_mask & (1u32 << s)) == 0 {
                        Some(s)
                    } else {
                        let pref = free_mask & u32::from(out.entry.or_mask);
                        if pref != 0 {
                            Some(pref.trailing_zeros() as usize)
                        } else if free_mask != 0 {
                            Some(free_mask.trailing_zeros() as usize)
                        } else {
                            None
                        }
                    }
                } else {
                    let pref = free_mask & u32::from(out.entry.or_mask);
                    if pref != 0 {
                        Some(pref.trailing_zeros() as usize)
                    } else if free_mask != 0 {
                        Some(free_mask.trailing_zeros() as usize)
                    } else {
                        None
                    }
                };
                let Some(sor) = chosen else {
                    return Some(NV_ERR_INSUFFICIENT_RESOURCES);
                };
                // Clear any previous SOR slot held by this display_id before assigning `sor`.
                s = 0;
                while s < 4 {
                    if self.sor_assign[s] == display_id && s != sor {
                        self.sor_assign[s] = 0;
                    }
                    s += 1;
                }
                self.sor_assign[sor] = display_id;
                s = 0;
                while s < 4 {
                    let dpy = self.sor_assign[s];
                    idx::put_u32(params, 0x18 + s * 4, dpy);
                    let off = 0x28 + s * 8;
                    idx::put_u32(params, off, dpy);
                    idx::put_u32(params, off + 4, u32::from(dpy != 0));
                    s += 1;
                }
                Some(NV_OK)
            }
            ctrl::NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE => {
                if params.len() < core::mem::size_of::<Nv0073SpecificSetHdmiEnableParams>() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                let display_id = idx::u32(params, 4);
                if Nv0073GetEdidV2Header::validate_single_display_id(display_id).is_err() {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                Some(NV_ERR_NOT_SUPPORTED)
            }
            NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER => {
                if params.len() < 20 {
                    return Some(NV_ERR_INVALID_ARGUMENT);
                }
                Some(NV_ERR_NOT_SUPPORTED)
            }
            _ => None,
        }
    }
}

// ============================================================================
// Maxwell GMMU V1 BAR1 Identity Mapping (580.178.04 REA)
// ============================================================================

/// `NV_PBUS_BAR0_WINDOW` (`0x001700`) — selects 64 KiB VRAM window at `NV_PRAMIN` (`0x700000`).
pub const REG_PBUS_BAR0_WINDOW: u32 = 0x001700;
/// `NV_PBUS_BAR1_BLOCK` (`0x001704`) — BAR1 instance block pointer & mode (`_nv039290rm`).
pub const REG_PBUS_BAR1_BLOCK: u32 = 0x001704;
/// `NV_PBUS_BIND_STATUS` (`0x001710`) — poll bits `[1:0] == 0` after binding `0x1704`.
pub const REG_PBUS_BIND_STATUS: u32 = 0x001710;
/// `NV_PRAMIN` BAR0 base (`0x700000`, 1 MiB aperture).
pub const REG_PRAMIN_BASE: u32 = 0x700000;
/// `NV_PFB_PRI_MMU_CTRL` (`0x100c80`) — bit 0: big page size (0=128K, 1=64K); bit 15: inv done.
pub const REG_PFB_PRI_MMU_CTRL: u32 = 0x100c80;
/// `NV_PFB_PRI_MMU_INVALIDATE_PDB` (`0x100cb8`) — `_nv040940rm`.
pub const REG_PFB_PRI_MMU_INVALIDATE_PDB: u32 = 0x100cb8;
/// `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`) — `_nv040663rm`.
pub const REG_PFB_PRI_MMU_INVALIDATE: u32 = 0x100cbc;
/// BAR1 MMU TLB invalidate trigger (`TRIGGER | ALL_VA | HUBTLB_ONLY`, `bar1_setup.rs`).
pub const MMU_INVALIDATE_BAR1: u32 = 0x8000_0005;
/// `NV_PFB_PRI_MMU_CTRL` bit 15 (`INVALIDATE_DONE`, `_nv040663rm` `test $0x80, %ah`).
pub const MMU_CTRL_INVALIDATE_DONE: u32 = 0x8000;

/// Encodes a Maxwell GMMU V1 big-page PDE (`_nv040765rm` + `_nv040763rm`) pointing to a
/// VIDMEM big-page table covering 128 MiB (`size = 0` FULL, `aperture_big = 1` VIDMEM,
/// `aperture_small = 0` INVALID).
#[inline]
pub const fn v1_pde_big_vidmem(pt_phys: u64) -> [u32; 2] {
    let dw0 = ((((pt_phys >> 12) as u32) & 0x0fff_ffff) << 4) | 1;
    [dw0, 0]
}

/// Encodes a Maxwell GMMU V1 VIDMEM RW pitch PTE (`_nv040780rm` + `_nv040773rm`):
/// `dw0 = ((phys >> 12) << 4) | VALID(1)`, `dw1 = volatile ? 1 : 0` (`aperture=0` VIDMEM, `kind=0`).
#[inline]
pub const fn v1_pte_vidmem(phys: u64, volatile: bool) -> [u32; 2] {
    let dw0 = ((((phys >> 12) as u32) & 0x0fff_ffff) << 4) | 1;
    let dw1 = if volatile { 1 } else { 0 };
    [dw0, dw1]
}

/// Encodes Maxwell GMMU V1 instance block words at `+0x200..+0x20c` (`_nv040835rm` + `_nv040839rm`):
/// `[pdb_lo, pdb_hi, va_limit_lo, va_limit_hi]`, targeting VIDMEM (`aperture = 0`).
#[inline]
pub const fn v1_inst_block_words(pdb_phys: u64, va_limit_bytes: u64) -> [u32; 4] {
    let limit = if va_limit_bytes > 0 {
        (va_limit_bytes - 1) | 0xfff
    } else {
        0xfff
    };
    let pdb_lo = (pdb_phys as u32) & !0xfff;
    let pdb_hi = ((pdb_phys >> 32) as u32) & 0xff;
    [pdb_lo, pdb_hi, limit as u32, (limit >> 32) as u32]
}

/// Encodes `NV_PBUS_BAR1_BLOCK` (`0x1704`) bind word for a VIDMEM instance block (`_nv039290rm`).
#[inline]
pub const fn bar1_block_bind_vidmem(inst_phys: u64) -> u32 {
    0x8000_0000 | (((inst_phys >> 12) as u32) & 0x0fff_ffff)
}

/// Encodes `NV_PBUS_BAR1_BLOCK` (`0x1704`) unbind mask (`_nv039617rm`).
#[inline]
pub const fn bar1_block_unbind(cur: u32) -> u32 {
    cur & 0x4fff_ffff
}

/// Encodes `NV_PFB_PRI_MMU_INVALIDATE_PDB` (`0x100cb8`) for a VIDMEM PDB (`_nv040940rm`).
#[inline]
pub const fn mmu_invalidate_pdb_vidmem(pdb_phys: u64) -> u32 {
    (((pdb_phys >> 12) as u32) & 0x0fff_ffff) << 4
}

// ============================================================================
// EVO v02_05 (NV9570) PDISP Hardware Runtime Encoders & State (580.178.04 REA)
// ============================================================================

/// `NV_PDISP_DSI_INST_MEM0` (`0x610010`) — `_nv025112rm`.
pub const REG_PDISP_DSI_INST_MEM0: u32 = 0x610010;
/// `NV_PDISP_DSI_RM_INTR_DISPATCH` (`0x610088`).
pub const REG_PDISP_DSI_RM_INTR_DISPATCH: u32 = 0x610088;
/// `NV_PDISP_DSI_RM_INTR_EN0_AWAKEN` (`0x6100a0`).
pub const REG_PDISP_DSI_RM_INTR_EN0_AWAKEN: u32 = 0x6100a0;
/// `NV_PDISP_DSI_RM_INTR_SV` (`0x6100ac`, W1C: bit0=SV1, bit1=SV2, bit2=SV3) — `_nv024491rm`.
pub const REG_PDISP_DSI_RM_INTR_SV: u32 = 0x6100ac;
/// `NV_PDISP_DSI_RM_INTR_EN0_SV` (`0x6100b0`, `0x307`) — `_nv023114rm`.
pub const REG_PDISP_DSI_RM_INTR_EN0_SV: u32 = 0x6100b0;
/// `NV_PDISP_DSI_SUPERVISOR_MAIN` (`0x6101d0`, bit 31 = `RESTART_TRIGGER`) — `_nv022940rm`.
pub const REG_PDISP_DSI_SUPERVISOR_MAIN: u32 = 0x6101d0;
/// `NV_PDISP_DSI_SUPERVISOR_HEAD(h)` (`0x6101d4 + h * 0x800`) — `_nv024208rm`.
pub const REG_PDISP_DSI_SUPERVISOR_HEAD0: u32 = 0x6101d4;
/// `NV_PDISP_CHNCTL_CORE` (`0x610490`) — `_nv023280rm`.
pub const REG_PDISP_CHNCTL_CORE: u32 = 0x610490;
/// `NV_PDISP_CHNCTL_BASE(h)` (`0x6104a0 + h * 0x10`) — `_nv023280rm`.
pub const REG_PDISP_CHNCTL_BASE0: u32 = 0x6104a0;
/// `NV_PDISP_CHNCTL_CURS(h)` (`0x610560 + h * 0x10`) — `_nv023280rm`.
pub const REG_PDISP_CHNCTL_CURS0: u32 = 0x610560;
/// `NV_PDISP_PBBASE(ch)` (`0x610494 + ch * 0x10`, `ch in 0..=8`) — `_nv023498rm`.
pub const REG_PDISP_PBBASE_CORE: u32 = 0x610494;
/// `NV_PDISP_SUBDEV(ch)` (`0x610498 + ch * 0x10`).
pub const REG_PDISP_SUBDEV_CORE: u32 = 0x610498;
/// `NV_PDISP_CLIENT_ID(ch)` (`0x61049c + ch * 0x10`).
pub const REG_PDISP_CLIENT_ID_CORE: u32 = 0x61049c;
/// Pascal GP102+ `PBBASE(ch)` (`0x611494 + ch * 0x10`); `SUBDEV`/`CLIENT_ID` follow at `+4`/`+8`.
pub const REG_PDISP_PBBASE_CORE_GP102: u32 = 0x611494;
/// `NV_PDISP_CLK_REM_VPLL(h)` (`0x612200 + h * 0x800`).
pub const REG_PDISP_CLK_REM_VPLL0: u32 = 0x612200;
/// `NV_PDISP_CLK_REM_SOR(s)` (`0x612300 + s * 0x800`).
pub const REG_PDISP_CLK_REM_SOR0: u32 = 0x612300;
/// `NV_PDISP_VPLL_CFG(h)` (`0x614140 + h * 0x800`) — `_nv020442rm`.
pub const REG_PDISP_VPLL0_CFG: u32 = 0x614140;
/// `NV_PDISP_VPLL_COEFF(h)` (`0x614144 + h * 0x800`).
pub const REG_PDISP_VPLL0_COEFF: u32 = 0x614144;
/// `NV_PDISP_VPLL_CFG2(h)` (`0x61414c + h * 0x800`).
pub const REG_PDISP_VPLL0_CFG2: u32 = 0x61414c;
/// `NV_PDISP_VPLL_SSD0(h)` (`0x614150 + h * 0x800`, bits `[31:16]` = `SDM_DIN`).
pub const REG_PDISP_VPLL0_SSD0: u32 = 0x614150;
/// `NV_PDISP_RG_DPCA(h)` (`0x616340 + h * 0x800`, bits `[31:16]` frame counter, `[15:0]` line).
pub const REG_PDISP_RG0_DPCA: u32 = 0x616340;
/// `NV_PDISP_SOR_PWR(s)` (`0x61c004 + s * 0x800`) — `_nv057037rm`.
pub const REG_PDISP_SOR0_PWR: u32 = 0x61c004;
/// `NV_PDISP_SOR_PLL0(s)` (`0x61c00c + s * 0x800`) — `_nv056929rm` + GM200 VBIOS IED.
pub const REG_PDISP_SOR0_PLL0: u32 = 0x61c00c;
/// `NV_PDISP_SOR_PLL1(s)` (`0x61c010 + s * 0x800`).
pub const REG_PDISP_SOR0_PLL1: u32 = 0x61c010;
/// `NV_PDISP_SOR_PLL2(s)` (`0x61c014 + s * 0x800`) — `_nv025760rm`.
pub const REG_PDISP_SOR0_PLL2: u32 = 0x61c014;
/// `NV_PDISP_SOR_PLL3(s)` (`0x61c018 + s * 0x800`) — `_nv057028rm`.
pub const REG_PDISP_SOR0_PLL3: u32 = 0x61c018;
/// `NV_PDISP_SOR_LANE_SEQ_CTL(s)` (`0x61c080 + s * 0x800`).
pub const REG_PDISP_SOR0_LANE_SEQ_CTL: u32 = 0x61c080;
/// EVO user-area BAR0 base (`0x640000`, stride `0x1000` per channel).
pub const REG_PDISP_USER_BASE: u32 = 0x640000;

/// EVO v02_05 Display Instance Memory total size (32 KiB, 64 KiB aligned; `_nv037476rm`).
pub const EVO_INSTMEM_BYTES: u64 = 0x8000;
/// What the EVO display keeps in VRAM: instance memory at `+0`, the BAR1 tables at
/// [`EVO_BAR1_TABLES_OFFSET`].
const EVO_VRAM_BYTES: u64 = 0x18_0000;
pub const EVO_BAR1_TABLES_OFFSET: u64 = 0x8_0000;
/// Instance block, directories and page tables of a 256 MiB BAR1 map: `0xd000` bytes on Pascal,
/// `0xc000` on Maxwell.
pub const EVO_BAR1_TABLES_BYTES: u64 = 0x1_0000;

/// Where that region starts: at the top of VRAM, or below the LS PMU and golden-context carves on
/// a chip that has them. A top guard too small for all three (GP104/GP106 limited to 512 MiB) leaves
/// it at the top, and the PMU session, which is told the ranges, does not start then.
pub const fn evo_vram_base(chip: ChipId, vram_bytes: u64) -> u64 {
    if pmu_i2c::uses_carve(chip) {
        let below = pmu_i2c::carves_base(vram_bytes).saturating_sub(EVO_VRAM_BYTES);
        let (allocator_end, ..) = legacy_vram_window(chip, vram_bytes);
        if below >= allocator_end {
            return below;
        }
    }
    (vram_bytes & !0x000f_ffff).saturating_sub(EVO_VRAM_BYTES)
}

/// EVO v02_05 Hash Table entries (512 × 8 bytes = 4 KiB at instmem `+0x0000`).
pub const EVO_HASH_ENTRIES: usize = 512;
/// First 16-byte index in EVO instmem for ContextDMA descriptors (`0x1000 >> 4 = 0x100`).
pub const EVO_CTXDMA_FIRST_IDX: u32 = 0x100;

/// Physical aperture encoding for EVO Display Instance Memory, PBBASE, and ContextDMA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EvoAperture {
    VidMem = 1,
    SysCoh = 2,
    SysNonCoh = 3,
}

impl EvoAperture {
    /// Target bits `[1:0]` for EVO ContextDMA descriptor `w0` (`_nv037462rm`: 1=VIDMEM, 2=SYS_NONCOH, 3=SYS_COH).
    #[inline]
    pub const fn ctxdma_target(self) -> u32 {
        match self {
            Self::VidMem => 1,
            Self::SysNonCoh => 2,
            Self::SysCoh => 3,
        }
    }

    /// Target bits `[1:0]` for `NV_PDISP_DSI_INST_MEM0` (`0x610010`) and `PBBASE` (`0x610494`).
    #[inline]
    pub const fn reg_target(self) -> u32 {
        self as u32
    }
}

/// Encodes `NV_PDISP_DSI_INST_MEM0` (`0x610010`) — `_nv025112rm`.
/// `phys_64k` must be 64 KiB aligned.
#[inline]
pub const fn evo_inst_mem0_reg(phys_64k: u64, target: EvoAperture) -> u32 {
    ((((phys_64k >> 16) as u32) & 0x00ff_ffff) << 8) | target.reg_target() | 0x8
}

/// Computes the exact 9-bit EVO v02_05 hash table bucket index (`_nv037479rm`).
#[inline]
pub const fn evo_hash_index(h_ctxdma: u32, client: u32, chn_num: u32) -> u32 {
    let p1 = ((chn_num >> 4) & 1) | ((client >> 9) & 0x1f);
    let p2 = ((chn_num << 5) & 0x1e0) | (h_ctxdma >> 27);
    let p3 = client & 0x1ff;
    let p4 = ((h_ctxdma >> 18) ^ (h_ctxdma >> 9) ^ h_ctxdma) & 0x1ff;
    (p1 ^ p2 ^ p3 ^ p4) & 0x1ff
}

/// Encodes an 8-byte EVO v02_05 hash table entry (`_nv037470rm` / `_nv037460rm`).
/// `inst_32b_idx` is the ContextDMA offset inside Display Instance Memory in 32-byte units (`byte_off >> 5`).
#[inline]
pub const fn evo_hash_entry(
    h_ctxdma: u32,
    client: u32,
    chn_num: u32,
    inst_32b_idx: u32,
) -> [u32; 2] {
    let w0 = h_ctxdma;
    let w1 = (client & 0x3fff) | ((inst_32b_idx << 14) & 0x07ff_c000) | (chn_num << 27);
    [w0, w1]
}

/// Encodes a 24-byte (6 dword) EVO v02_05 ContextDMA descriptor (`_nv037462rm`).
#[inline]
pub const fn evo_ctxdma_descriptor(
    target: EvoAperture,
    phys_base: u64,
    limit: u64,
    pte_kind: u8,
) -> [u32; 6] {
    let w0 = target.ctxdma_target() | 0x08 /* BIG_PAGE default */ | 0x40 /* PHYS_VALID */ | ((pte_kind as u32) << 20);
    let w1 = (phys_base >> 8) as u32;
    let w2 = ((phys_base.saturating_add(limit)) >> 8) as u32;
    [w0, w1, w2, 0, 0, 0]
}

/// Encodes `NV_PDISP_PBBASE` (`0x610494 + ch * 0x10`) for a 4 KiB pushbuffer ring
/// (`_nv022648rm` / `_nv023498rm`: target `1=VIDMEM, 2=SYS_NONCOH, 3=SYS_COH`).
#[inline]
pub const fn evo_pbbase_reg(pb_phys: u64, target: EvoAperture) -> u32 {
    ((((pb_phys >> 12) as u32) & 0x0fff_ffff) << 4) | target.ctxdma_target()
}

/// EVO v02_05 channel descriptor returned by [`evo_channel_info`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoChannelInfo {
    pub chn_num: u32,
    pub chnctl_reg: u32,
    pub is_dma: bool,
    pub is_core: bool,
}

/// Maps an EVO v02_05 RM channel class + instance to its hardware channel number and `CHNCTL` BAR0 offset.
#[inline]
pub const fn evo_channel_info(ch_class: u32, instance: u32) -> Option<EvoChannelInfo> {
    match ch_class {
        0x947d | 0x957d | 0x977d | 0x987d => Some(EvoChannelInfo {
            chn_num: 0,
            chnctl_reg: REG_PDISP_CHNCTL_CORE,
            is_dma: true,
            is_core: true,
        }),
        0x927c if instance < 4 => Some(EvoChannelInfo {
            chn_num: 1 + instance,
            chnctl_reg: REG_PDISP_CHNCTL_BASE0 + instance * 0x10,
            is_dma: true,
            is_core: false,
        }),
        0x917a if instance < 4 => Some(EvoChannelInfo {
            chn_num: 0x11 + instance,
            chnctl_reg: REG_PDISP_CHNCTL_CURS0 + instance * 0x10,
            is_dma: false,
            is_core: false,
        }),
        _ => None,
    }
}

/// Supported GM200 VPLL pixel clock range in kHz.
pub const EVO_VPLL_MIN_PCLK_KHZ: u32 = 20_000;
pub const EVO_VPLL_MAX_PCLK_KHZ: u32 = 600_000;

/// Maxwell GM200 VPLL fractional coefficients for `NV_PDISP_VPLL_COEFF` (`0x614144`) and
/// `NV_PDISP_VPLL_SSD0` (`0x614150`) from 27 MHz XTAL reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoVpllCoeffs {
    pub m: u8,
    pub n: u8,
    pub pl: u8,
    pub sdm_din: i16,
}

impl EvoVpllCoeffs {
    /// Computes VPLL `(M, N, PL, SDM_DIN)` for `pclk_khz` from a 27_000 kHz XTAL, keeping
    /// VCO inside `[600_000, 1_400_000]` kHz (GM200 VPLL spec). Returns `None` if `pclk_khz`
    /// is outside `[EVO_VPLL_MIN_PCLK_KHZ, EVO_VPLL_MAX_PCLK_KHZ]`.
    ///
    /// Hardware formula verified against live GM200 (`0x614144 = 0x00072701`, `0x614150 = 0x0da10000`
    /// -> `27_000 * (39 + 0.5 + 3489/8192) / (1 * 7) = 154_000.0 kHz`):
    /// `f_out = 27_000 * (N + 0.5 + SDM_DIN / 8192) / (M * PL)`.
    pub const fn try_compute(pclk_khz: u32) -> Option<Self> {
        if pclk_khz < EVO_VPLL_MIN_PCLK_KHZ || pclk_khz > EVO_VPLL_MAX_PCLK_KHZ {
            return None;
        }
        let pclk = pclk_khz;
        let target_vco: u64 = 1_080_000;
        let mut pl = (target_vco / (pclk as u64)) as u32;
        if pl < 2 {
            pl = 2;
        }
        if pl > 63 {
            pl = 63;
        }
        let vco_khz = (pclk as u64) * (pl as u64);
        // If vco_khz < 640_000 and pl < 63, bump pl by 1.
        let (pl, vco_khz) = if vco_khz < 640_000 && pl < 63 {
            let pl2 = pl + 1;
            (pl2, (pclk as u64) * (pl2 as u64))
        } else {
            (pl, vco_khz)
        };
        let m: u32 = 1;
        // Scale by 8192: n_scaled = round(vco_khz * m * 8192 / 27_000)
        let n_scaled = (vco_khz * (m as u64) * 8192 + 13_500) / 27_000;
        // Hardware adds +0.5 (= +4096) before SDM_DIN, with SDM_DIN in [-4096, 4095].
        let n = (n_scaled / 8192) as u32;
        let rem = (n_scaled % 8192) as i32;
        let sdm_din = (rem - 4096) as i16;
        Some(Self {
            m: m as u8,
            n: n as u8,
            pl: pl as u8,
            sdm_din,
        })
    }

    #[inline]
    pub const fn coeff_reg(self) -> u32 {
        (self.m as u32) | ((self.n as u32) << 8) | ((self.pl as u32) << 16)
    }

    #[inline]
    pub const fn ssd0_reg(self) -> u32 {
        ((self.sdm_din as u16) as u32) << 16
    }

    /// Resulting pixel clock in kHz for verification.
    #[inline]
    pub const fn actual_khz(self) -> u32 {
        let num = 27_000i64 * ((self.n as i64) * 8192 + 4096 + (self.sdm_din as i64));
        let den = (self.m as i64) * (self.pl as i64) * 8192;
        ((num + den / 2) / den) as u32
    }
}

pub const EVO_MAX_MEM_HANDLES: usize = 128;
pub const EVO_MAX_CTXDMA_HANDLES: usize = 128;
pub const EVO_MAX_CHANNELS: usize = 16;

#[derive(Clone, Copy)]
pub struct EvoMemEntry {
    pub in_use: bool,
    pub h_client: u32,
    pub h_memory: u32,
    pub phys_addr: u64,
    pub size: u64,
    pub target: EvoAperture,
    pub pte_kind: u8,
}

impl EvoMemEntry {
    pub const fn empty() -> Self {
        Self {
            in_use: false,
            h_client: 0,
            h_memory: 0,
            phys_addr: 0,
            size: 0,
            target: EvoAperture::VidMem,
            pte_kind: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EvoCtxDmaEntry {
    pub in_use: bool,
    pub h_client: u32,
    pub h_ctxdma: u32,
    pub h_memory: u32,
    pub phys_base: u64,
    pub limit: u64,
    pub target: EvoAperture,
    pub pte_kind: u8,
    pub inst_16b_idx: u32,
}

impl EvoCtxDmaEntry {
    pub const fn empty() -> Self {
        Self {
            in_use: false,
            h_client: 0,
            h_ctxdma: 0,
            h_memory: 0,
            phys_base: 0,
            limit: 0,
            target: EvoAperture::VidMem,
            pte_kind: 0,
            inst_16b_idx: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EvoChannelEntry {
    pub in_use: bool,
    pub h_client: u32,
    pub h_channel: u32,
    pub ch_class: u32,
    pub instance: u32,
    pub chn_num: u32,
    pub chnctl_reg: u32,
    pub is_dma: bool,
}

impl EvoChannelEntry {
    pub const fn empty() -> Self {
        Self {
            in_use: false,
            h_client: 0,
            h_channel: 0,
            ch_class: 0,
            instance: 0,
            chn_num: 0,
            chnctl_reg: 0,
            is_dma: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EvoHashSlot {
    pub in_use: bool,
    pub chn_num: u8,
    pub h_client: u32,
    pub h_ctxdma: u32,
}

impl EvoHashSlot {
    pub const fn empty() -> Self {
        Self {
            in_use: false,
            chn_num: 0,
            h_client: 0,
            h_ctxdma: 0,
        }
    }
}

/// Pascal GOP takeover record of one GPU: what the VBIOS/UEFI GOP left running on it, read
/// before anything is reprogrammed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GopTakeover {
    /// Heads the GOP drives (bit per head): the OR of the armed `SOR_SET_CONTROL` owner masks.
    pub heads: u32,
    /// SORs the GOP drives (bit per SOR); never powered or reprogrammed by the takeover.
    pub sors: u32,
    /// The GOP SORs whose armed `SOR_SET_CONTROL` protocol (bits 11:8) is `DP_A` or `DP_B`
    /// (bit per SOR). A GOP SOR armed for TMDS is not in it.
    pub dp_sors: u32,
    /// End of the GOP heads' live scanout surfaces in VRAM, rounded up to 1 MiB. Display
    /// allocations on this GPU start above it.
    pub fb_end: u64,
    /// DCB DP outputs (dpy bit per output) the GOP lit on one of its SORs.
    pub dpys: u32,
    /// Pad macro (`0..4`, +1; 0 = none) whose `CLK_REM_LINK_CTRL` routes to a GOP SOR.
    pub pad: u32,
}

impl GopTakeover {
    pub const fn empty() -> Self {
        Self {
            heads: 0,
            sors: 0,
            dp_sors: 0,
            fb_end: 0,
            dpys: 0,
            pad: 0,
        }
    }
}

/// Fixed-capacity `.bss` runtime table tracking EVO v02_05 BAR1, Display Instance Memory,
/// registered memory handles, ContextDMA descriptors, hash buckets, and allocated channels.
pub struct EvoRuntimeState {
    pub active: bool,
    pub gpu_id: u32,
    pub bar1_bound: bool,
    pub bar1_inst_phys: u64,
    pub bar1_pdb_phys: u64,
    pub instmem_phys: u64,
    /// Pascal GP102+ (`0x9870` / `NV987D`): DMA pushbuffer registers at `0x611494` and
    /// `SUBDEV = 0x0001_0000` (stock 580.196.07 Quadro P400 BAR0 trace).
    pub pascal: bool,
    /// Pascal GOP takeover: the Core the VBIOS/UEFI GOP left armed (state 5 at load) stays
    /// allocated and is connected in place instead of being torn down first. Set at each init
    /// of this GPU's display (`set_gop_takeover`); every `gop_*` query is 0 while it is clear.
    pub gop_core_in_place: bool,
    /// This GPU's GOP takeover record; meaningful only while `gop_core_in_place` is set.
    pub gop: GopTakeover,
    pub mems: [EvoMemEntry; EVO_MAX_MEM_HANDLES],
    pub ctxdmas: [EvoCtxDmaEntry; EVO_MAX_CTXDMA_HANDLES],
    pub channels: [EvoChannelEntry; EVO_MAX_CHANNELS],
    /// Tracks occupied EVO 512-entry hash slots with client and channel ownership.
    pub hash_slots: [EvoHashSlot; EVO_HASH_ENTRIES],
}

impl EvoRuntimeState {
    pub const fn empty() -> Self {
        Self {
            active: false,
            gpu_id: 0,
            bar1_bound: false,
            bar1_inst_phys: 0,
            bar1_pdb_phys: 0,
            instmem_phys: 0,
            pascal: false,
            gop_core_in_place: false,
            gop: GopTakeover::empty(),
            mems: [EvoMemEntry::empty(); EVO_MAX_MEM_HANDLES],
            ctxdmas: [EvoCtxDmaEntry::empty(); EVO_MAX_CTXDMA_HANDLES],
            channels: [EvoChannelEntry::empty(); EVO_MAX_CHANNELS],
            hash_slots: [EvoHashSlot::empty(); EVO_HASH_ENTRIES],
        }
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.gpu_id = 0;
        self.bar1_bound = false;
        self.bar1_inst_phys = 0;
        self.bar1_pdb_phys = 0;
        self.instmem_phys = 0;
        self.pascal = false;
        self.gop_core_in_place = false;
        self.gop = GopTakeover::empty();
        let mut i = 0;
        while i < EVO_MAX_MEM_HANDLES {
            self.mems[i].in_use = false;
            i += 1;
        }
        i = 0;
        while i < EVO_MAX_CTXDMA_HANDLES {
            self.ctxdmas[i].in_use = false;
            i += 1;
        }
        i = 0;
        while i < EVO_MAX_CHANNELS {
            self.channels[i].in_use = false;
            i += 1;
        }
        i = 0;
        while i < EVO_HASH_ENTRIES {
            self.hash_slots[i].in_use = core::hint::black_box(false);
            self.hash_slots[i].chn_num = 0;
            self.hash_slots[i].h_client = 0;
            self.hash_slots[i].h_ctxdma = 0;
            i += 1;
        }
    }

    /// Records this GPU's GOP takeover at display init: `Some` when its Core was GOP-armed,
    /// `None` (a cold Core) ends any takeover an earlier init of this GPU recorded.
    pub fn set_gop_takeover(&mut self, rec: Option<GopTakeover>) {
        self.gop_core_in_place = rec.is_some();
        self.gop = match rec {
            Some(r) => r,
            None => GopTakeover::empty(),
        };
    }

    /// This GPU's GOP takeover record, `None` without a takeover.
    pub fn gop_takeover(&self) -> Option<&GopTakeover> {
        if self.gop_core_in_place {
            Some(&self.gop)
        } else {
            None
        }
    }

    /// GOP takeover: heads the GOP drives (bit per head); 0 without a takeover.
    pub fn gop_heads(&self) -> u32 {
        self.gop_takeover().map_or(0, |g| g.heads)
    }

    /// GOP takeover: dpy bits of the DP outputs the GOP lit; 0 without a takeover.
    pub fn gop_dpys(&self) -> u32 {
        self.gop_takeover().map_or(0, |g| g.dpys)
    }

    /// GOP takeover: the lowest VRAM address display allocations may use; 0 without a takeover.
    pub fn gop_fb_reserve(&self) -> u64 {
        self.gop_takeover().map_or(0, |g| g.fb_end)
    }

    /// GOP takeover: `sor` is driven by the GOP (and left alone).
    pub fn gop_owns_sor(&self, sor: u32) -> bool {
        sor < 32
            && self
                .gop_takeover()
                .is_some_and(|g| g.sors & (1 << sor) != 0)
    }

    pub fn register_mem(
        &mut self,
        h_client: u32,
        h_memory: u32,
        phys_addr: u64,
        size: u64,
        target: EvoAperture,
        pte_kind: u8,
    ) -> Result<(), u32> {
        let mut free_slot = None;
        let mut i = 0;
        while i < EVO_MAX_MEM_HANDLES {
            if self.mems[i].in_use
                && self.mems[i].h_client == h_client
                && self.mems[i].h_memory == h_memory
            {
                self.mems[i].phys_addr = phys_addr;
                self.mems[i].size = size;
                self.mems[i].target = target;
                self.mems[i].pte_kind = pte_kind;
                return Ok(());
            }
            if !self.mems[i].in_use && free_slot.is_none() {
                free_slot = Some(i);
            }
            i += 1;
        }
        let Some(slot) = free_slot else {
            return Err(NV_ERR_INSUFFICIENT_RESOURCES);
        };
        self.mems[slot] = EvoMemEntry {
            in_use: true,
            h_client,
            h_memory,
            phys_addr,
            size,
            target,
            pte_kind,
        };
        Ok(())
    }

    pub fn find_mem(&self, h_client: u32, h_memory: u32) -> Option<EvoMemEntry> {
        let mut i = 0;
        while i < EVO_MAX_MEM_HANDLES {
            if self.mems[i].in_use
                && self.mems[i].h_client == h_client
                && self.mems[i].h_memory == h_memory
            {
                return Some(self.mems[i]);
            }
            i += 1;
        }
        None
    }

    /// Allocates a ContextDMA slot and returns `(slot, prev_entry, inst_offset_bytes, 6-dword descriptor)`.
    ///
    /// `limit` is inclusive: as RM's `ctxdmaConstruct_IMPL`, `offset + limit` must lie inside the
    /// memory object, or the descriptor would let the display engine read past it.
    pub fn alloc_ctxdma(
        &mut self,
        h_client: u32,
        h_ctxdma: u32,
        h_memory: u32,
        offset: u64,
        limit: u64,
    ) -> Result<(usize, EvoCtxDmaEntry, u64, [u32; 6]), u32> {
        let mem = self
            .find_mem(h_client, h_memory)
            .ok_or(NV_ERR_INVALID_ARGUMENT)?;
        let last = offset.checked_add(limit).filter(|&last| last < mem.size);
        if last
            .and_then(|last| mem.phys_addr.checked_add(last))
            .is_none()
        {
            return Err(INVALID_LIMIT.0);
        }
        let phys_base = mem.phys_addr + offset;
        let mut slot = None;
        let mut i = 0;
        while i < EVO_MAX_CTXDMA_HANDLES {
            if self.ctxdmas[i].in_use
                && self.ctxdmas[i].h_client == h_client
                && self.ctxdmas[i].h_ctxdma == h_ctxdma
            {
                slot = Some(i);
                break;
            }
            if !self.ctxdmas[i].in_use && slot.is_none() {
                slot = Some(i);
            }
            i += 1;
        }
        let Some(idx) = slot else {
            return Err(NV_ERR_INSUFFICIENT_RESOURCES);
        };
        let prev = self.ctxdmas[idx];
        // 32-byte stride (2 × 16-byte units) in instmem starting at +0x1000 (`0x100 << 4`).
        let inst_16b_idx = EVO_CTXDMA_FIRST_IDX + (idx as u32) * 2;
        self.ctxdmas[idx] = EvoCtxDmaEntry {
            in_use: true,
            h_client,
            h_ctxdma,
            h_memory,
            phys_base,
            limit,
            target: mem.target,
            pte_kind: mem.pte_kind,
            inst_16b_idx,
        };
        let desc = evo_ctxdma_descriptor(mem.target, phys_base, limit, mem.pte_kind);
        Ok((idx, prev, u64::from(inst_16b_idx) << 4, desc))
    }

    pub fn rollback_ctxdma(&mut self, slot: usize, prev: EvoCtxDmaEntry) {
        if slot < EVO_MAX_CTXDMA_HANDLES {
            self.ctxdmas[slot] = prev;
        }
    }

    pub fn find_ctxdma(&self, h_client: u32, h_ctxdma: u32) -> Option<EvoCtxDmaEntry> {
        let mut i = 0;
        while i < EVO_MAX_CTXDMA_HANDLES {
            if self.ctxdmas[i].in_use
                && self.ctxdmas[i].h_client == h_client
                && self.ctxdmas[i].h_ctxdma == h_ctxdma
            {
                return Some(self.ctxdmas[i]);
            }
            i += 1;
        }
        None
    }

    pub fn find_channel(&self, h_client: u32, h_channel: u32) -> Option<EvoChannelEntry> {
        let mut i = 0;
        while i < EVO_MAX_CHANNELS {
            if self.channels[i].in_use
                && self.channels[i].h_client == h_client
                && self.channels[i].h_channel == h_channel
            {
                return Some(self.channels[i]);
            }
            i += 1;
        }
        None
    }

    /// Computes hash slot and 8-byte entry to bind `h_ctxdma` to `h_channel` (using hardware
    /// `client_id = 1`, matching `NV_PDISP_CLIENT_ID` programmed during channel allocation).
    /// Returns `(bucket, hash_offset_bytes, entry)`.
    pub fn bind_ctxdma(
        &mut self,
        h_client: u32,
        h_channel: u32,
        h_ctxdma: u32,
        hw_client_id: u32,
    ) -> Result<(usize, u64, [u32; 2]), u32> {
        let ch = self
            .find_channel(h_client, h_channel)
            .ok_or(NV_ERR_INVALID_ARGUMENT)?;
        let ctx = self
            .find_ctxdma(h_client, h_ctxdma)
            .ok_or(NV_ERR_INVALID_ARGUMENT)?;
        let chn_u8 = ch.chn_num as u8;
        let start = evo_hash_index(h_ctxdma, hw_client_id, ch.chn_num) as usize;
        // Linear probe within the 512-entry EVO hash table: scan for an existing
        // `(h_client, chn_num, h_ctxdma)` binding before reusing an earlier freed hole
        // so rebinding after a colliding neighbor is freed never duplicates the entry.
        let mut probe = 0usize;
        let mut first_free = None;
        let mut chosen = None;
        while probe < EVO_HASH_ENTRIES {
            let b = (start + probe) & (EVO_HASH_ENTRIES - 1);
            let slot = self.hash_slots[b];
            if slot.in_use {
                if slot.h_client == h_client && slot.chn_num == chn_u8 && slot.h_ctxdma == h_ctxdma
                {
                    chosen = Some(b);
                    break;
                }
            } else if first_free.is_none() {
                first_free = Some(b);
            }
            probe += 1;
        }
        let Some(bucket) = chosen.or(first_free) else {
            return Err(NV_ERR_INSUFFICIENT_RESOURCES);
        };
        self.hash_slots[bucket] = EvoHashSlot {
            in_use: true,
            chn_num: chn_u8,
            h_client,
            h_ctxdma,
        };
        // `_nv037460rm` shifts 16-byte unit index right by 1 (32-byte units) for `_nv037470rm`.
        let entry = evo_hash_entry(h_ctxdma, hw_client_id, ch.chn_num, ctx.inst_16b_idx >> 1);
        Ok((bucket, (bucket as u64) * 8, entry))
    }

    pub fn has_any_channel(&self) -> bool {
        let mut i = 0;
        while i < EVO_MAX_CHANNELS {
            if self.channels[i].in_use {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Whether `h_client` still has a record here: any of its objects, or only `h_object`.
    pub fn holds_handles(&self, h_client: u32, h_object: Option<u32>) -> bool {
        let wanted = |client: u32, object: u32| {
            client == h_client && h_object.is_none_or(|wanted| wanted == object)
        };
        self.channels
            .iter()
            .any(|c| c.in_use && wanted(c.h_client, c.h_channel))
            || self
                .ctxdmas
                .iter()
                .any(|c| c.in_use && wanted(c.h_client, c.h_ctxdma))
            || self
                .mems
                .iter()
                .any(|m| m.in_use && wanted(m.h_client, m.h_memory))
            || self
                .hash_slots
                .iter()
                .any(|h| h.in_use && wanted(h.h_client, h.h_ctxdma))
    }

    /// Reserves an EVO hardware channel slot before programming hardware registers.
    /// Rejects duplicate hardware channel ownership (`chn_num`) across handles/clients so a second
    /// allocation cannot clobber an active channel.
    pub fn reserve_channel(
        &mut self,
        h_client: u32,
        h_channel: u32,
        ch_class: u32,
        instance: u32,
        info: EvoChannelInfo,
    ) -> Result<usize, u32> {
        let mut free_slot = None;
        let mut i = 0;
        while i < EVO_MAX_CHANNELS {
            if self.channels[i].in_use {
                if self.channels[i].chn_num == info.chn_num {
                    return Err(NV_ERR_STATE_IN_USE);
                }
                if self.channels[i].h_client == h_client && self.channels[i].h_channel == h_channel
                {
                    return Err(NV_ERR_STATE_IN_USE);
                }
            } else if free_slot.is_none() {
                free_slot = Some(i);
            }
            i += 1;
        }
        let Some(slot) = free_slot else {
            return Err(NV_ERR_INSUFFICIENT_RESOURCES);
        };
        self.channels[slot] = EvoChannelEntry {
            in_use: true,
            h_client,
            h_channel,
            ch_class,
            instance,
            chn_num: info.chn_num,
            chnctl_reg: info.chnctl_reg,
            is_dma: info.is_dma,
        };
        Ok(slot)
    }

    pub fn unreserve_channel(&mut self, slot: usize) {
        if slot < EVO_MAX_CHANNELS {
            self.channels[slot].in_use = false;
        }
    }

    /// Finds up to `out.len()` occupied hash buckets owned by `h_client` matching `h_ctxdma`
    /// and/or `chn_num`, writing `(bucket_idx, byte_offset)` into `out` WITHOUT clearing software
    /// state until hardware PRAMIN zeroing is confirmed via `clear_hash_bucket`.
    pub fn find_hash_buckets(
        &self,
        h_client: u32,
        h_ctxdma: Option<u32>,
        chn_num: Option<u8>,
        start_bucket: usize,
        out: &mut [(usize, u64); 16],
    ) -> (usize, usize) {
        let mut found = 0usize;
        let mut b = start_bucket;
        while b < EVO_HASH_ENTRIES && found < out.len() {
            let slot = self.hash_slots[b];
            let matches_ctx = h_ctxdma.is_some_and(|ctx| slot.h_ctxdma == ctx);
            let matches_chn = chn_num.is_some_and(|chn| slot.chn_num == chn);
            if slot.in_use && slot.h_client == h_client && (matches_ctx || matches_chn) {
                out[found] = (b, (b as u64) * 8);
                found += 1;
            }
            b += 1;
        }
        (found, b)
    }

    pub fn clear_hash_bucket(&mut self, bucket: usize) {
        if bucket < EVO_HASH_ENTRIES {
            self.hash_slots[bucket] = EvoHashSlot::empty();
        }
    }

    pub fn has_hash_refs_for_ctxdma(&self, h_client: u32, h_ctxdma: u32) -> bool {
        let mut b = 0usize;
        while b < EVO_HASH_ENTRIES {
            let hs = self.hash_slots[b];
            if hs.in_use && hs.h_client == h_client && hs.h_ctxdma == h_ctxdma {
                return true;
            }
            b += 1;
        }
        false
    }

    pub fn has_hash_refs_for_channel(&self, h_client: u32, chn_num: u8) -> bool {
        let mut b = 0usize;
        while b < EVO_HASH_ENTRIES {
            let hs = self.hash_slots[b];
            if hs.in_use && hs.h_client == h_client && hs.chn_num == chn_num {
                return true;
            }
            b += 1;
        }
        false
    }

    pub fn has_ctxdma_refs_for_mem(&self, h_client: u32, h_memory: u32) -> bool {
        let mut i = 0usize;
        while i < EVO_MAX_CTXDMA_HANDLES {
            let c = self.ctxdmas[i];
            if c.in_use && c.h_client == h_client && c.h_memory == h_memory {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Removes any memory/ctxdma/channel matching `(h_client, h_object)` once all hardware
    /// hash references have been cleared; keeps any ContextDMA descriptor or channel slot
    /// reserved while hash references still point to it. Returns `(owned, retained)`: whether a
    /// record matched, and whether one had to be kept.
    pub fn release_object_handles_if_unreferenced(
        &mut self,
        h_client: u32,
        h_object: u32,
    ) -> (bool, bool) {
        let mut owned = false;
        let mut retained = false;
        let mut i = 0;
        while i < EVO_MAX_CHANNELS {
            if self.channels[i].in_use
                && self.channels[i].h_client == h_client
                && self.channels[i].h_channel == h_object
            {
                owned = true;
                if !self.has_hash_refs_for_channel(h_client, self.channels[i].chn_num as u8) {
                    self.channels[i].in_use = false;
                } else {
                    retained = true;
                }
            }
            i += 1;
        }
        i = 0;
        while i < EVO_MAX_CTXDMA_HANDLES {
            if self.ctxdmas[i].in_use
                && self.ctxdmas[i].h_client == h_client
                && self.ctxdmas[i].h_ctxdma == h_object
            {
                owned = true;
                if !self.has_hash_refs_for_ctxdma(h_client, h_object) {
                    self.ctxdmas[i].in_use = false;
                } else {
                    retained = true;
                }
            }
            i += 1;
        }
        i = 0;
        while i < EVO_MAX_MEM_HANDLES {
            if self.mems[i].in_use
                && self.mems[i].h_client == h_client
                && self.mems[i].h_memory == h_object
            {
                owned = true;
                if !self.has_ctxdma_refs_for_mem(h_client, h_object) {
                    self.mems[i].in_use = false;
                } else {
                    retained = true;
                }
            }
            i += 1;
        }
        (owned, retained)
    }
}

const NV_ERR_INSUFFICIENT_RESOURCES: u32 = 0x1a;
const NV_ERR_STATE_IN_USE: u32 = nv_rs_abi::NvStatus::STATE_IN_USE.0;

/// GM200+ hybrid pad registers: `0xd970 + pad * 0x50` (mode), `+0xc` (bit 0 = power down).
const HYBRID_PAD_BASE: u32 = 0xd970;
const HYBRID_PAD_STRIDE: u32 = 0x50;

fn hybrid_pad_set_i2c<R: RegisterIo, D: FnMut(u32)>(regs: &mut R, pad: u32, delay_us: &mut D) {
    let base = HYBRID_PAD_BASE + pad * HYBRID_PAD_STRIDE;
    if let Ok(pwr) = regs.read32(base + 0xc) {
        let _ = regs.write32(base + 0xc, pwr & !1);
    }
    if let Ok(mode) = regs.read32(base) {
        let _ = regs.write32(base, mode | 0x1);
        let _ = regs.write32(base, (mode & !0xc003) | 0xc001);
    }
    delay_us(100);
}

fn hybrid_pad_set_aux<R: RegisterIo>(regs: &mut R, pad: u32) {
    let base = HYBRID_PAD_BASE + pad * HYBRID_PAD_STRIDE;
    if let Ok(mode) = regs.read32(base) {
        let _ = regs.write32(base, mode & !0x1);
        let _ = regs.write32(base, (mode & !0xc003) | 0x2);
    }
    if let Ok(pwr) = regs.read32(base + 0xc) {
        let _ = regs.write32(base + 0xc, pwr | 1);
    }
}

/// GP102+ (`NV9870`) VPLL coefficients for `pclk_khz` from the 27 MHz reference:
/// `out = 27 MHz * (N + 1/2 + SDM/8192) / M / P` with `M = 1` and `P = floor(1620 MHz / pclk)`
/// (the highest VCO <= 1620 MHz, P <= 31). Returns `(NV_PDISP_VPLL_COEFF, NV_PDISP_VPLL_SSD0)`, i.e.
/// `P << 16 | N << 8 | M` and `SDM << 16`.
///
/// `[T]` Stock 580.196.07 on a Quadro P400 (VPLL of head 3 read back in seven modes):
/// 148.5 MHz `0x000a3601`/`0x1000_0000`, 146.25 MHz `0x000b3b01`/`0x02ab_0000`,
/// 135 MHz `0x000c3b01`, 108 MHz `0x000f3b01`, 65 MHz `0x00183901`, 40 MHz `0x001f2d01`.
pub fn gp10x_vpll_coeffs(pclk_khz: u32) -> Option<(u32, u32)> {
    if !(20_000..=600_000).contains(&pclk_khz) {
        return None;
    }
    // P is at most 31 (stock 40 MHz: P 31, not 40).
    let p = (1_620_000 / pclk_khz).clamp(1, 31);
    // N_eff * 8192 = pclk * P * 8192 / 27000, rounded; N_eff = N + 1/2 + SDM / 8192.
    let n_eff_q13 = (u64::from(pclk_khz) * u64::from(p) * 8192 + 13_500) / 27_000;
    let n_q13 = n_eff_q13.checked_sub(4096)?;
    let n = (n_q13 >> 13) as u32;
    let sdm = (n_q13 & 0x1fff) as u32;
    if !(8..=255).contains(&n) {
        return None;
    }
    Some(((p << 16) | (n << 8) | 1, sdm << 16))
}

/// GP102+ single-link TMDS route: `(NV_PDISP_CLK_REM_LINK_CTRL register, route byte)`.
/// Register `0x612308 + pad_macro * 0x100 + (B ? 0x80 : 0)`, route `(SOR + 1) | (B ? 0x30 : 0)`.
/// `[T]` Stock P400 outputs: SOR0/A `0x612308 = 0x501`, SOR0/B `0x612388 = 0x531`,
/// SOR1/B on pad macro 1 `0x612488 = 0x532` (after the `0x500` step).
pub const fn gp10x_tmds_link_route(pad_macro: u32, sor: u32, sublink_b: bool) -> (u32, u32) {
    let macro_idx = if pad_macro > 3 { 3 } else { pad_macro };
    let reg = 0x0061_2308 + macro_idx * 0x100 + if sublink_b { 0x80 } else { 0 };
    let route = ((sor & 0xf) + 1) | if sublink_b { 0x30 } else { 0 };
    (reg, route)
}

/// GP102+ supervisor-3 OR route mask written to `0x619e08 + head * 0x10`:
/// bit `4 * SOR + (B ? 1 : 3)`. `[T]` Stock P400: SOR0/A `0x8`, SOR0/B `0x2`, SOR1/B `0x20`.
pub const fn gp10x_sv3_or_route(sor: u32, sublink_b: bool) -> u32 {
    1u32 << (4 * (sor & 3) + if sublink_b { 1 } else { 3 })
}

/// The `0x619e08 + other * 0x10` route of a head that is not the one SV3 enables on `sor`. It
/// keeps the route of every SOR the Core still gives that head (`owners`: the head masks of
/// `0x640200 + sor * 0x20`) and loses `sor`, which the enabled head now drives, and the SORs it
/// no longer owns. `[T]` Stock P400: SV3 reads each head's route and writes it back unless the
/// head's own SOR changes.
pub const fn gp10x_sv3_other_route(route: u32, other: u32, sor: u32, owners: [u32; 4]) -> u32 {
    let mut keep = 0;
    let mut s = 0;
    while s < 4 {
        if s != (sor & 3) && owners[s as usize] & (1 << (other & 3)) != 0 {
            keep |= 0xf << (4 * s);
        }
        s += 1;
    }
    route & keep
}

#[cfg(test)]
#[path = "evo_v0205_gop_tests.rs"]
mod gop_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn gp10x_vpll_coeffs_match_stock_p400() {
        for (pclk, coeff, ssd0) in [
            (148_500, 0x000a_3601, 0x1000_0000),
            (146_250, 0x000b_3b01, 0x02ab_0000),
            (135_000, 0x000c_3b01, 0x1000_0000),
            (108_000, 0x000f_3b01, 0x1000_0000),
        ] {
            assert_eq!(
                super::gp10x_vpll_coeffs(pclk),
                Some((coeff, ssd0)),
                "{pclk}"
            );
        }
        assert_eq!(
            super::gp10x_vpll_coeffs(65_000).map(|c| c.0),
            Some(0x0018_3901)
        );
        assert_eq!(
            super::gp10x_vpll_coeffs(40_000).map(|c| c.0),
            Some(0x001f_2d01)
        );
        assert_eq!(super::gp10x_vpll_coeffs(19_999), None);
        assert_eq!(super::gp10x_vpll_coeffs(600_001), None);
    }

    #[test]
    fn gp10x_tmds_routes_match_stock_p400() {
        assert_eq!(
            super::gp10x_tmds_link_route(0, 0, false),
            (0x0061_2308, 0x01)
        );
        assert_eq!(
            super::gp10x_tmds_link_route(0, 0, true),
            (0x0061_2388, 0x31)
        );
        assert_eq!(
            super::gp10x_tmds_link_route(1, 1, true),
            (0x0061_2488, 0x32)
        );
        assert_eq!(super::gp10x_sv3_or_route(0, false), 0x08);
        assert_eq!(super::gp10x_sv3_or_route(0, true), 0x02);
        assert_eq!(super::gp10x_sv3_or_route(1, true), 0x20);
    }

    #[test]
    fn gp10x_sv3_leaves_the_routes_of_other_heads() {
        use super::gp10x_sv3_other_route as other;
        // Head 0 is lit on SOR0/B (0x2) when head 3 is enabled on SOR1: head 0 keeps its route.
        assert_eq!(other(0x02, 0, 1, [0x1, 0x8, 0, 0]), 0x02);
        // Head 0 drives SOR0 and SOR2; both stay.
        assert_eq!(other(0x0802, 0, 1, [0x1, 0x8, 0x1, 0]), 0x0802);
        // The SOR moves from head 0 to head 3: head 0 loses it, and only it.
        assert_eq!(other(0x0802, 0, 0, [0x8, 0, 0x1, 0]), 0x0800);
        // Even if the old owner bit were still there, two heads never route to one SOR.
        assert_eq!(other(0x02, 0, 0, [0x9, 0, 0, 0]), 0);
        // A head that was detached keeps nothing.
        assert_eq!(other(0x20, 1, 0, [0x8, 0, 0, 0]), 0);
    }

    #[test]
    fn ctxdma_must_lie_inside_its_memory() {
        let mut rt = super::EvoRuntimeState::empty();
        rt.active = true;
        rt.register_mem(
            1,
            0x2001,
            0x10_0000,
            0x2_0000,
            super::EvoAperture::VidMem,
            0,
        )
        .unwrap();
        let bad = Err(super::INVALID_LIMIT.0);
        let mut at = |off: u64, limit: u64| {
            rt.alloc_ctxdma(1, 0x3001, 0x2001, off, limit)
                .map(|(slot, ..)| slot)
        };
        assert_eq!(at(0, 0x2_0000), bad); // one byte past the end
        assert_eq!(at(0x1_0000, 0x1_0000), bad);
        assert_eq!(at(0x2_0000, 0), bad); // starts past the end
        assert_eq!(at(u64::MAX, 1), bad); // wraps
        assert_eq!(at(1, u64::MAX), bad);
        assert!(at(0, 0x1_ffff).is_ok());
        assert!(at(0x1_0000, 0xffff).is_ok());
        assert_eq!(rt.ctxdmas.iter().filter(|c| c.in_use).count(), 1);
        assert_eq!(rt.ctxdmas[0].phys_base, 0x11_0000);
        // A refused request leaves the descriptor of the same handle as it was.
        assert_eq!(
            rt.alloc_ctxdma(1, 0x3001, 0x2001, 0, 0x2_0000).map(|_| ()),
            bad.map(|_: usize| ())
        );
        assert_eq!(rt.ctxdmas[0].phys_base, 0x11_0000);

        // Memory registered at the top of the address space does not wrap either.
        rt.register_mem(
            1,
            0x2002,
            u64::MAX - 0xff,
            0x1000,
            super::EvoAperture::VidMem,
            0,
        )
        .unwrap();
        assert!(rt.alloc_ctxdma(1, 0x3002, 0x2002, 0, 0xfff).is_err());
    }

    use super::*;
    use crate::gpu::display_outputs::read_prom_dcb_board_info_checked_into;
    use nv_rs_abi::NvStatus;

    /// Real 128-byte EDID from EIZO S2431W attached to MSI GTX 980 Ti `DVI-I-1` (1920x1200@60Hz).
    const EIZO_S2431W_EDID: [u8; 128] = [
        0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x15, 0xc3, 0x87, 0x18, 0x01, 0x01, 0x01,
        0x01, 0x14, 0x11, 0x01, 0x03, 0x80, 0x34, 0x21, 0x78, 0xea, 0xef, 0x95, 0xa3, 0x54, 0x4c,
        0x9b, 0x26, 0x0f, 0x50, 0x54, 0xa1, 0x08, 0x00, 0xa9, 0x40, 0x81, 0x80, 0x81, 0x40, 0xb3,
        0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x28, 0x3c, 0x80, 0xa0, 0x70, 0xb0,
        0x23, 0x40, 0x30, 0x20, 0x36, 0x00, 0x07, 0x44, 0x21, 0x00, 0x00, 0x1a, 0x00, 0x00, 0x00,
        0xff, 0x00, 0x32, 0x30, 0x30, 0x33, 0x30, 0x30, 0x35, 0x37, 0x0a, 0x20, 0x20, 0x20, 0x20,
        0x00, 0x00, 0x00, 0xfd, 0x00, 0x3b, 0x3d, 0x1f, 0x4c, 0x11, 0x00, 0x0a, 0x20, 0x20, 0x20,
        0x20, 0x20, 0x20, 0x00, 0x00, 0x00, 0xfc, 0x00, 0x53, 0x32, 0x34, 0x33, 0x31, 0x57, 0x0a,
        0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00, 0xbf,
    ];

    /// Minimal PMGR bitbang I2C EEPROM slave responding at 7-bit address `0x50` on `active_port`.
    struct MockEdidI2c {
        ovr_reg: u32,
        edid: [u8; 128],
        prev_scl: bool,
        prev_sda: bool,
        phase: u8, // 0=idle, 1=addr, 2=write_off, 3=read_byte
        cur_byte: u8,
        bit_idx: u8,
        addr: u8,
        cur_off: usize,
        drive_sda_low: bool,
    }

    impl MockEdidI2c {
        fn new(active_port: u32, edid: [u8; 128]) -> Self {
            Self {
                ovr_reg: pmgr_i2c::PMGR_I2C_BASE
                    + active_port * pmgr_i2c::PMGR_I2C_STRIDE
                    + pmgr_i2c::OFF_OVERRIDE,
                edid,
                prev_scl: true,
                prev_sda: true,
                phase: 0,
                cur_byte: 0,
                bit_idx: 0,
                addr: 0,
                cur_off: 0,
                drive_sda_low: false,
            }
        }
    }

    impl RegisterIo for MockEdidI2c {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset != self.ovr_reg {
                return Ok(0);
            }
            let sda_in = if self.drive_sda_low {
                0
            } else {
                pmgr_i2c::OVERRIDE_SDA_IN
            };
            Ok(pmgr_i2c::OVERRIDE_SCL_IN | sda_in)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset != self.ovr_reg || (value & pmgr_i2c::OVERRIDE_SIGNALS_ENABLE) == 0 {
                return Ok(());
            }
            let scl = (value & pmgr_i2c::OVERRIDE_SCL_OUT) != 0;
            let sda = (value & pmgr_i2c::OVERRIDE_SDA_OUT) != 0;

            if self.prev_scl && scl && self.prev_sda && !sda {
                // START / repeated START
                self.phase = 1;
                self.bit_idx = 0;
                self.cur_byte = 0;
                self.drive_sda_low = false;
            } else if self.prev_scl && scl && !self.prev_sda && sda {
                // STOP
                self.phase = 0;
                self.drive_sda_low = false;
            } else if !self.prev_scl && scl {
                // Rising SCL edge
                match self.phase {
                    1 | 2 => {
                        if self.bit_idx < 8 {
                            self.cur_byte = (self.cur_byte << 1) | u8::from(sda);
                            self.bit_idx += 1;
                        } else {
                            self.bit_idx = 0;
                            if self.phase == 1 {
                                self.addr = self.cur_byte >> 1;
                                if (self.cur_byte & 1) != 0 && self.addr == pmgr_i2c::DDC_EDID_ADDR
                                {
                                    self.phase = 3;
                                    self.cur_byte = self.edid[self.cur_off & 0x7f];
                                    self.cur_off = (self.cur_off + 1) & 0x7f;
                                } else {
                                    self.phase = 2;
                                    self.cur_byte = 0;
                                }
                            } else {
                                if self.addr == pmgr_i2c::DDC_EDID_ADDR {
                                    self.cur_off = usize::from(self.cur_byte);
                                }
                                self.cur_byte = 0;
                            }
                        }
                    }
                    3 => {
                        if self.bit_idx < 8 {
                            self.bit_idx += 1;
                        } else if !sda {
                            // Master ACK -> prepare next byte
                            self.bit_idx = 0;
                            self.cur_byte = self.edid[self.cur_off & 0x7f];
                            self.cur_off = (self.cur_off + 1) & 0x7f;
                        } else {
                            self.phase = 0;
                        }
                    }
                    _ => {}
                }
            } else if self.prev_scl && !scl {
                // Falling SCL edge
                match self.phase {
                    1 | 2 => {
                        self.drive_sda_low = self.bit_idx == 8
                            && (self.phase == 2 || (self.cur_byte >> 1) == pmgr_i2c::DDC_EDID_ADDR);
                    }
                    3 if self.bit_idx < 8 => {
                        self.drive_sda_low = ((self.cur_byte >> (7 - self.bit_idx)) & 1) == 0;
                    }
                    _ => {
                        self.drive_sda_low = false;
                    }
                }
            }
            self.prev_scl = scl;
            self.prev_sda = sda;
            Ok(())
        }
    }

    /// The EVO display shares the top of VRAM with the LS PMU and golden-context carves.
    #[test]
    fn evo_vram_is_clear_of_the_pmu_carves_and_the_allocator() {
        use crate::gpu::pmu_i2c::{CarveLayout, ReservedRange, GOLDEN_CARVE_BYTES};
        const MIB: u64 = 1 << 20;
        let ranges = |base: u64| {
            [
                ReservedRange {
                    base,
                    bytes: EVO_INSTMEM_BYTES,
                },
                ReservedRange {
                    base: base + EVO_BAR1_TABLES_OFFSET,
                    bytes: EVO_BAR1_TABLES_BYTES,
                },
            ]
        };
        for (chip, mib) in [
            (ChipId::Gp104, 8192),
            (ChipId::Gp104, 7680),
            (ChipId::Gp104, 7679), // not 2 MiB aligned
            (ChipId::Gp104, 640),
            (ChipId::Gp104, 528),
            (ChipId::Gp106, 6144),
            (ChipId::Gp106, 3072),
            (ChipId::Gp106, 5120),
        ] {
            let vram = mib * MIB;
            let base = evo_vram_base(chip, vram);
            assert_eq!(base & 0xffff, 0, "the register takes 64 KiB units");
            assert!(base >= legacy_vram_window(chip, vram).0, "{chip:?} {mib}");
            let layout = CarveLayout::from_vram(Some(vram), vram, &[], &ranges(base)).unwrap();
            let golden = layout.golden_base(vram, &[], &ranges(base)).unwrap();
            assert_eq!(golden, layout.base - GOLDEN_CARVE_BYTES);
            assert!(base + EVO_VRAM_BYTES <= golden, "{chip:?} {mib}");
        }
        // No room for all: the display stays at the top, and the PMU session is refused.
        let vram = 512 * MIB;
        let base = evo_vram_base(ChipId::Gp104, vram);
        assert_eq!(base, vram - EVO_VRAM_BYTES);
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &ranges(base)).is_none());
        // Chips without the carves, among them a GM107 with a guard of only a few MiB.
        for (chip, mib) in [
            (ChipId::Gp107, 2048),
            (ChipId::Gm107, 2048),
            (ChipId::Gm200, 12288),
        ] {
            let vram = mib * MIB;
            let base = evo_vram_base(chip, vram);
            assert_eq!(base, vram - EVO_VRAM_BYTES);
            assert!(base >= legacy_vram_window(chip, vram).0);
        }
    }

    #[test]
    fn probes_gm200_980ti_dvi_i_digital_edid_and_excludes_crt_and_wfd() {
        const SLICE: &[u8] = include_bytes!("../../tests/fixtures/gm200-980ti-dcb.bin");
        const DCB_OFFSET: usize = 0x5075;
        let mut rom = [0u8; DCB_OFFSET + SLICE.len()];
        rom[DCB_OFFSET..].copy_from_slice(SLICE);
        // The fixture holds only the DCB; the checked reader finds it through the legacy ROM header.
        rom[0..2].copy_from_slice(&[0x55, 0xaa]);
        rom[0x36..0x38].copy_from_slice(&(DCB_OFFSET as u16).to_le_bytes());

        let mut topo = PreGspDisplayTopology::empty();
        assert!(
            read_prom_dcb_board_info_checked_into(&mut topo.board, |off| {
                let mut word = [0u8; 4];
                for (i, b) in word.iter_mut().enumerate() {
                    *b = rom.get(off as usize + i).copied().unwrap_or(0);
                }
                Ok::<u32, ()>(u32::from_le_bytes(word))
            }),
            "valid GM200 DCB"
        );
        topo.finalize_init(0x0000_0800, ArchFamily::Maxwell2, 4);

        // Display IDs as stock numbers them: the CRT (output 1) from bit 0, the others from bit 8
        // in I2C port order.
        let id = |i: usize| topo.board.display_id_for_output(i).unwrap();
        let (out0, crt, out3, out5) = (id(0), id(1), id(3), id(5));
        let (out6, out7) = (id(6), id(7));
        assert_eq!((out0, crt), (1 << 8, 1));

        // Physical mask excludes output 9 (WFD writeback), keeping outputs 0..=8.
        assert_eq!(topo.physical_display_mask(), 0xff01);
        // Supported pre-GSP EVO mask advertises only TMDS outputs (0, 3, 5, 6, 8), excluding CRT
        // (output 1), native DP (outputs 2, 4, 7), and WFD (output 9).
        let sup_mask = topo.supported_display_mask();
        assert_eq!(sup_mask, out0 | out3 | out5 | out6 | id(8));
        assert_ne!(sup_mask & out0, 0); // DVI-I TMDS
        assert_eq!(sup_mask & crt, 0); // DVI-I CRT excluded until DAC modeset is implemented
        assert_eq!(sup_mask & (id(2) | id(4) | out7), 0); // native DP excluded

        let mut io = MockEdidI2c::new(0, EIZO_S2431W_EDID);
        let mut delay = |_us: u32| {};

        // GET_SUPPORTED_DISPLAYS (0x00730107)
        let mut sup = [0u8; 12];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_DISPLAYS,
                &mut sup,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&sup, 4), sup_mask);

        // GET_CONNECT_STATE (0x00730108): only output 0 (DVI-I TMDS) connects; output 1 (CRT on same
        // I2C port 0) stays disconnected because EIZO S2431W EDID byte 20 has digital bit 7 set.
        let mut conn = [0u8; 16];
        idx::put_u32(&mut conn, 8, sup_mask);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                &mut conn,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&conn, 8), out0);

        // Shared DDC port sibling invalidation: if output 1 (CRT) had stale cached state and only
        // output 0 (TMDS on port 0) is queried, probing port 0 clears its sibling too.
        topo.connected_mask |= crt;
        topo.edids[1].len = 128;
        let mut single_conn = [0u8; 16];
        idx::put_u32(&mut single_conn, 8, out0);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                &mut single_conn,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&single_conn, 8), out0);
        assert_eq!(topo.connected_mask & crt, 0);
        assert!(topo.cached_edid(1).is_none());

        // GET_CONNECTOR_DATA for output 0 reports DVI-I (0x30), connector index 0.
        let mut cd = [0u8; 80];
        idx::put_u32(&mut cd, 4, out0);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA,
                &mut cd,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&cd, 0x10), 1);
        assert_eq!(idx::u32(&cd, 0x18), 0x30);

        // GET_EDID_V2 returns the exact 128-byte EIZO S2431W EDID and honors caller buffer_size.
        let mut edid_req = [0u8; 16 + 256];
        idx::put_u32(&mut edid_req, 4, out0);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2,
                &mut edid_req,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&edid_req, 8), 128);
        assert_eq!(&edid_req[16..16 + 128], &EIZO_S2431W_EDID);

        let mut edid_small = [0u8; 16 + 256];
        idx::put_u32(&mut edid_small, 4, out0);
        idx::put_u32(&mut edid_small, 8, 64);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2,
                &mut edid_small,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&edid_small, 8), 64);
        assert_eq!(&edid_small[16..16 + 64], &EIZO_S2431W_EDID[..64]);

        // DFP_ASSIGN_SOR assigns SOR 0 for output 0 (`or_mask = 0x1`), rejects the CRT,
        // and returns NV_ERR_INSUFFICIENT_RESOURCES when all candidate SORs are excluded.
        let mut assign = [0u8; 80];
        idx::put_u32(&mut assign, 4, out0);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&assign, 0x28), out0);
        assert_eq!(idx::u32(&assign, 0x2c), 1);

        let mut assign_crt = [0u8; 80];
        idx::put_u32(&mut assign_crt, 4, crt);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_crt,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_ERR_INVALID_ARGUMENT)
        );

        let mut assign_excl = [0u8; 80];
        idx::put_u32(&mut assign_excl, 4, out0);
        assign_excl[8] = 0x0f; // exclude all SORs (u8 at +8)
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_excl,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_ERR_INSUFFICIENT_RESOURCES)
        );

        // displayId == 0 reports current sorAssignList and returns NV_OK.
        let mut assign_query = [0u8; 80];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_query,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&assign_query, 0x28), out0);

        // Active SOR exclusivity (#17): GM200 supported TMDS outputs 3 and 5
        // share or_mask 0x4. Activate output 3 on SOR 2, then assign output 5 ->
        // must pick a free crossbar SOR rather than clobbering active SOR 2!
        assert_ne!(sup_mask & out3, 0);
        assert_ne!(sup_mask & out5, 0);
        let mut assign_out3 = [0u8; 80];
        idx::put_u32(&mut assign_out3, 4, out3);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out3,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(topo.sor_assign[2], out3);
        assert_eq!(idx::u32(&assign_out3, 0x18 + 2 * 4), out3);
        assert_eq!(idx::u32(&assign_out3, 0x28 + 2 * 8), out3);
        topo.set_head_active(1, out3, true);
        let mut boot_dpys = [0u8; 8];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS,
                &mut boot_dpys,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&boot_dpys, 4), out3);
        let mut assign_out5 = [0u8; 80];
        idx::put_u32(&mut assign_out5, 4, out5);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out5,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(topo.sor_assign[2], out3); // active owner preserved!
        assert!(topo.sor_assign.contains(&out5));
        // Detaching head 1 releases SOR 2 ownership.
        topo.set_head_active(1, 0, false);
        assert_eq!(topo.sor_assign[2], 0);

        // Failed in-place enable (`clear_head_active_keep_attempted_sor`) clears GET_ACTIVE / active_mask
        // while keeping SOR 2 reserved against reuse by output 5 until confirmed detach clears it.
        let mut assign_out3_retry = [0u8; 80];
        idx::put_u32(&mut assign_out3_retry, 4, out3);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out3_retry,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(topo.sor_assign[2], out3);
        topo.set_head_active(0, out3, true);
        topo.clear_head_active_keep_attempted_sor(0, 0);
        assert_eq!(topo.active_head_mask, 0);
        assert_eq!(topo.active_mask, 0);
        assert_eq!(topo.pending_detach_mask, out3);
        assert_eq!(topo.sor_assign[2], out3);
        // Output 5 also prefers SOR 2, but SOR 2 stays reserved while head 0 is pending detach.
        let mut assign_out5_pending = [0u8; 80];
        idx::put_u32(&mut assign_out5_pending, 4, out5);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out5_pending,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(topo.sor_assign[2], out3);
        assert!(topo
            .sor_assign
            .iter()
            .enumerate()
            .any(|(s, &d)| s != 2 && d == out5));
        // Confirmed detach of head 0 releases SOR 2 so DFP_ASSIGN_SOR(displayId == 0) clears it.
        topo.set_head_active(0, 0, false);
        assert_eq!(topo.pending_detach_mask, 0);
        assert_eq!(topo.sor_assign[2], 0);

        // A first enable that fails after its update was submitted (Pascal SOR power-up not
        // confirmed) never had an active display: the attempted one is kept pending detach, so
        // its SOR stays reserved, and a confirmed detach releases it.
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out3_retry,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(topo.sor_assign[2], out3);
        topo.clear_head_active_keep_attempted_sor(0, out3);
        assert_eq!(topo.active_mask, 0);
        assert_eq!(topo.pending_detach_mask, out3);
        assert_eq!(topo.sor_assign[2], out3);
        // A second failed attempt on the same head for another display adds to the pending
        // record instead of replacing it: both SORs stay reserved.
        let mut assign_out5_again = [0u8; 80];
        idx::put_u32(&mut assign_out5_again, 4, out5);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_out5_again,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        let sor5 = topo.sor_assign.iter().position(|&d| d == out5).unwrap();
        assert_ne!(sor5, 2);
        topo.clear_head_active_keep_attempted_sor(0, out5);
        assert_eq!(topo.pending_detach_mask, out3 | out5);
        assert_eq!(topo.sor_assign[2], out3);
        assert_eq!(topo.sor_assign[sor5], out5);
        // A failed attempt on a head with an active display keeps both displays.
        topo.set_head_active(1, out7, true);
        topo.clear_head_active_keep_attempted_sor(1, out6);
        assert_eq!(topo.head_pending_detach_dpy[1], out7 | out6);
        assert_eq!(topo.active_mask, 0);
        topo.set_head_active(1, 0, false);
        // The confirmed detach of head 0 releases both of its SORs.
        topo.set_head_active(0, 0, false);
        assert_eq!(topo.pending_detach_mask, 0);
        assert_eq!(topo.sor_assign[2], 0);
        assert_eq!(topo.sor_assign[sor5], 0);
        let mut query_sors = [0u8; 80];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut query_sors,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&query_sors, 0x28 + 2 * 8), 0);
        assert_eq!(idx::u32(&query_sors, 0x28 + 2 * 8 + 4), 0);

        // GET_CAPS_V2 sets CROSS_BAR_SUPPORTED (b1 bit 3 = 0x08) on DCB 0x41, clears on 0x40,
        // and DFP_ASSIGN_SOR returns NV_ERR_NOT_SUPPORTED on DCB 0x40.
        let mut caps = [0u8; 2];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CAPS_V2,
                &mut caps,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_ne!(caps[1] & 0x08, 0);
        topo.board.outputs.dcb_version = 0x40;
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CAPS_V2,
                &mut caps,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(caps[1] & 0x08, 0);
        let mut assign_v40 = [0u8; 80];
        idx::put_u32(&mut assign_v40, 4, 1);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut assign_v40,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_ERR_NOT_SUPPORTED)
        );
        topo.board.outputs.dcb_version = 0x41;

        // SET_MONITOR_POWER validates 20-byte struct length and reports NOT_SUPPORTED.
        let mut pwr_short = [0u8; 12];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER,
                &mut pwr_short,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_ERR_INVALID_ARGUMENT)
        );
        let mut pwr_ok_len = [0u8; 20];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER,
                &mut pwr_ok_len,
                Some(&mut io),
                &mut delay,
            ),
            Some(NV_ERR_NOT_SUPPORTED)
        );

        // GET_NUM_HEADS(active_only) and GET_ACTIVE track head activation/deactivation.
        let mut heads_active = [0u8; 12];
        idx::put_u32(&mut heads_active, 4, 1);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS,
                &mut heads_active,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&heads_active, 8), 0);

        topo.set_head_active(0, 1, true);
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS,
                &mut heads_active,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&heads_active, 8), 1);

        let mut active_p = [0u8; 20];
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE,
                &mut active_p,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&active_p, 0x0c), 1);

        topo.set_head_active(0, 0, false);
        assert_eq!(topo.active_head_mask, 0);
        assert_eq!(topo.active_mask, 0);
    }

    #[test]
    fn maxwell_v1_bar1_and_evo_encoders_match_580_rea() {
        // Maxwell GMMU V1 PDE/PTE/InstBlk/BAR1 bind
        assert_eq!(v1_pde_big_vidmem(0x1_7ff0_2000), [0x017f_f021, 0]);
        assert_eq!(v1_pte_vidmem(0x0010_0000, false), [0x0000_1001, 0]);
        assert_eq!(v1_pte_vidmem(0x0010_0000, true), [0x0000_1001, 1]);
        assert_eq!(
            v1_inst_block_words(0x1_7ff0_1000, 0x1000_0000),
            [0x7ff0_1000, 0x0000_0001, 0x0fff_ffff, 0]
        );
        assert_eq!(bar1_block_bind_vidmem(0x1_7ff0_0000), 0x8017_ff00);
        assert_eq!(bar1_block_unbind(0x8017_ff00), 0x0017_ff00);
        assert_eq!(mmu_invalidate_pdb_vidmem(0x1_7ff0_1000), 0x017f_f010);

        // Live GM200 PDISP_INST_MEM0 (0x610010): phys 0x1_7f65_0000 VIDMEM -> 0x017f_6509
        assert_eq!(
            evo_inst_mem0_reg(0x1_7f65_0000, EvoAperture::VidMem),
            0x017f_6509
        );

        // EVO 9-bit hash, entry, and ContextDMA descriptor
        let h_ctx = 0xc1d2_0001u32;
        let bucket = evo_hash_index(h_ctx, 1, 0);
        assert!(bucket < 512);
        let entry = evo_hash_entry(h_ctx, 1, 0, 0x80);
        assert_eq!(entry[0], h_ctx);
        assert_eq!(entry[1], 1 | (0x80 << 14));
        let desc = evo_ctxdma_descriptor(EvoAperture::VidMem, 0x0020_0000, 0x008f_ffff, 0);
        assert_eq!(desc[0], 0x49); // VIDMEM(1) | BIG_PAGE(8) | PHYS_VALID(0x40)
        assert_eq!(desc[1], 0x2000);
        assert_eq!(desc[2], 0xafff);
        assert_eq!(
            evo_pbbase_reg(0xbf75_b000, EvoAperture::SysCoh),
            0x00bf_75b3
        );

        // Live GM200 VPLL0 at 154_000 kHz (1920x1200@60Hz): M=1, N=39, PL=7, SDM_DIN=0x0da1
        let vpll = EvoVpllCoeffs::try_compute(154_000).expect("valid pclk");
        assert_eq!(vpll.coeff_reg(), 0x0007_2701);
        assert_eq!(vpll.ssd0_reg(), 0x0da1_0000);
        assert_eq!(vpll.actual_khz(), 154_000);
        assert!(EvoVpllCoeffs::try_compute(19_999).is_none());
        assert!(EvoVpllCoeffs::try_compute(600_001).is_none());

        // Other common desktop pixel clocks stay within +-2 kHz
        for pclk in [25_175u32, 65_000, 108_000, 148_500, 162_000] {
            let c = EvoVpllCoeffs::try_compute(pclk).expect("valid pclk");
            let actual = c.actual_khz();
            assert!(
                actual.abs_diff(pclk) <= 2,
                "pclk={pclk}, actual={actual}, coeffs={c:?}"
            );
        }

        // EvoRuntimeState full register -> ctxdma -> channel -> bind -> free lifecycle,
        // including duplicate hardware channel rejection, cross-client hash isolation, and
        // channel-close hash draining.
        let mut rt = EvoRuntimeState::empty();
        assert!(rt
            .register_mem(
                1,
                0xc1d1_0001,
                0x0020_0000,
                0x0090_0000,
                EvoAperture::VidMem,
                0
            )
            .is_ok());
        assert!(rt
            .register_mem(
                2,
                0xc1d1_0001,
                0x0040_0000,
                0x0090_0000,
                EvoAperture::VidMem,
                0
            )
            .is_ok());
        let (_s1, _p1, off, d) = rt
            .alloc_ctxdma(1, 0xc1d2_0001, 0xc1d1_0001, 0, 0x008f_ffff)
            .unwrap();
        assert_eq!(off, 0x1000);
        assert_eq!(d[0], 0x49);
        let (_s2, _p2, _off2, _d2) = rt
            .alloc_ctxdma(2, 0xc1d2_0001, 0xc1d1_0001, 0, 0x008f_ffff)
            .unwrap();

        let core_info = evo_channel_info(0x957d, 0).unwrap();
        let base0_info = evo_channel_info(0x927c, 0).unwrap();
        assert!(rt
            .reserve_channel(1, 0xc1d0_0010, 0x957d, 0, core_info)
            .is_ok());
        // Second handle targeting the same hardware chn_num (Core = 0) must be rejected with ABI STATE_IN_USE.
        assert_eq!(
            rt.reserve_channel(2, 0xc1d0_0099, 0x957d, 0, core_info),
            Err(NvStatus::STATE_IN_USE.0)
        );
        // Different hardware channel (Base0 = 1) for client 2 succeeds.
        assert!(rt
            .reserve_channel(2, 0xc1d0_0020, 0x927c, 0, base0_info)
            .is_ok());

        let (b1, h_off1, h_ent1) = rt.bind_ctxdma(1, 0xc1d0_0010, 0xc1d2_0001, 1).unwrap();
        assert_eq!(h_ent1[0], 0xc1d2_0001);
        assert_eq!(h_ent1[1], 1 | (0x80 << 14));
        assert_eq!(h_off1, u64::from(evo_hash_index(0xc1d2_0001, 1, 0)) * 8);
        let (b2, h_off2, _h_ent2) = rt.bind_ctxdma(2, 0xc1d0_0020, 0xc1d2_0001, 1).unwrap();

        // Freeing client 1's ContextDMA keeps its descriptor slot reserved while its hash bucket
        // is still uncleared, and releases it immediately once clear_hash_bucket confirms zeroing.
        let mut found = [(0usize, 0u64); 16];
        let (cnt, _) = rt.find_hash_buckets(1, Some(0xc1d2_0001), None, 0, &mut found);
        assert_eq!(cnt, 1);
        assert_eq!(found[0], (b1, h_off1));
        assert_eq!(
            rt.release_object_handles_if_unreferenced(1, 0xc1d2_0001),
            (true, true)
        );
        assert!(rt.ctxdmas[_s1].in_use); // still reserved while hash bucket b1 is uncleared
        assert!(rt.hash_slots[b1].in_use);
        rt.clear_hash_bucket(b1);
        assert!(!rt.hash_slots[b1].in_use);
        assert_eq!(
            rt.release_object_handles_if_unreferenced(1, 0xc1d2_0001),
            (true, false)
        );
        assert!(!rt.ctxdmas[_s1].in_use); // released once hash clear confirmed
        assert!(rt.hash_slots[b2].in_use);

        // Client 2's ContextDMA still points at its memory, so that memory is kept; client 1's is not.
        assert_eq!(
            rt.release_object_handles_if_unreferenced(2, 0xc1d1_0001),
            (true, true)
        );
        assert_eq!(
            rt.release_object_handles_if_unreferenced(1, 0xc1d1_0001),
            (true, false)
        );

        // Freeing client 2's channel keeps its channel reservation active while b2 is uncleared,
        // and releases it once b2 is confirmed cleared.
        let ch2_num = base0_info.chn_num as u8;
        let (cnt2, _) = rt.find_hash_buckets(2, None, Some(ch2_num), 0, &mut found);
        assert_eq!(cnt2, 1);
        assert_eq!(found[0], (b2, h_off2));
        assert_eq!(
            rt.release_object_handles_if_unreferenced(2, 0xc1d0_0020),
            (true, true)
        );
        assert_eq!(
            rt.reserve_channel(1, 0xc1d0_0098, 0x927c, 0, base0_info),
            Err(NvStatus::STATE_IN_USE.0)
        );
        rt.clear_hash_bucket(b2);
        assert!(!rt.hash_slots[b2].in_use);
        assert_eq!(
            rt.release_object_handles_if_unreferenced(2, 0xc1d0_0020),
            (true, false)
        );
        assert!(rt
            .reserve_channel(1, 0xc1d0_0098, 0x927c, 0, base0_info)
            .is_ok());
    }

    #[test]
    fn empty_evo_topology_stays_authoritative_and_returns_zero_supported_mask() {
        let mut topo = PreGspDisplayTopology::empty();
        topo.finalize_init(0x0000_0800, ArchFamily::Maxwell2, 2);
        assert!(topo.initialized);
        assert_eq!(topo.supported_display_mask(), 0);
        let mut sup = [0xffu8; 12];
        idx::put_u32(&mut sup, 0, 0);
        let mut delay = |_us: u32| {};
        assert_eq!(
            topo.handle_nv0073_ctrl(
                ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_DISPLAYS,
                &mut sup,
                None::<&mut MockEdidI2c>,
                &mut delay,
            ),
            Some(NV_OK)
        );
        assert_eq!(idx::u32(&sup, 4), 0);
    }

    #[test]
    fn rebind_after_colliding_hash_hole_reuses_existing_bucket() {
        let mut rt = EvoRuntimeState::empty();
        rt.active = true;
        let core_info = evo_channel_info(0x957d, 0).unwrap();
        let _ = rt
            .reserve_channel(1, 0xc1d0_0001, 0x957d, 0, core_info)
            .unwrap();
        rt.register_mem(1, 0x2001, 0x0010_0000, 0x10_0000, EvoAperture::VidMem, 0)
            .unwrap();
        let h1 = 0x3001u32;
        // Find a second ContextDMA handle that hashes to the same starting bucket as `h1`.
        let b_start = evo_hash_index(h1, 1, 0);
        let h2 = (0x3002u32..0x5000u32)
            .find(|&h| evo_hash_index(h, 1, 0) == b_start)
            .expect("colliding handle");
        let _ = rt.alloc_ctxdma(1, h1, 0x2001, 0, 0xffff).unwrap();
        let _ = rt.alloc_ctxdma(1, h2, 0x2001, 0, 0xffff).unwrap();
        let (b1, _, _) = rt.bind_ctxdma(1, 0xc1d0_0001, h1, 1).unwrap();
        let (b2, _, _) = rt.bind_ctxdma(1, 0xc1d0_0001, h2, 1).unwrap();
        assert_eq!(b1, b_start as usize);
        assert_eq!(b2, (b1 + 1) & (EVO_HASH_ENTRIES - 1));
        // Free first bucket creating a hole, then rebind `h2`: must update `b2`, not duplicate into `b1`.
        rt.clear_hash_bucket(b1);
        let (b2_rebound, _, _) = rt.bind_ctxdma(1, 0xc1d0_0001, h2, 1).unwrap();
        assert_eq!(b2_rebound, b2);
        assert!(!rt.hash_slots[b1].in_use);
        assert!(rt.hash_slots[b2].in_use);
    }
}
