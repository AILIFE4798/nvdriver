//! Kernel runtime for pre-GSP EVO v02_05 (`0x9570` / Maxwell2, Pascal) display bring-up:
//! - PROM VBIOS DCB 4.x topology parsing + live PMGR I2C DDC/EDID probing + `NV0073` dispatch
//! - Maxwell GMMU V1 1:1 BAR1 identity mapping via PRAMIN (`0x1700`/`0x1704`/`0x100cb8`/`0x100cbc`)
//! - EVO v02_05 Display Instance Memory (`0x610010`), 512-entry hash table, 24-byte ContextDMAs
//! - EVO v02_05 Core (`0x957d`), Base (`0x927c`), and CursorImm (`0x917a`) channel allocation
//! - EVO v02_05 Supervisor SV1/SV2/SV3 handling (VPLL + SOR TMDS clock/pad/power + restart)
//!
//! All mutable state lives in `.bss` (`EVO_TOPOLOGY`, `EVO_RUNTIME`) guarded by `nv_rs_rm_api_lock`
//! so kernel stack frames stay well below the 1 KiB gate limit.

use core::ffi::c_void;
use core::ptr;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::chip_arch::ArchFamily;
use nv_rs_core::gpu::display::DisplayProfile;
use nv_rs_core::gpu::display::nvdisp_pushbuf::{SOR_PROTOCOL_DP_A, SOR_PROTOCOL_DP_B};
use nv_rs_core::gpu::display_outputs::read_prom_dcb_board_info_checked_into;
use nv_rs_core::gpu::evo_v0205::{
    bar1_block_bind_vidmem, bar1_block_unbind, evo_channel_info, evo_inst_mem0_reg,
    evo_pbbase_reg, evo_vram_base, mmu_invalidate_pdb_vidmem, v1_inst_block_words, v1_pde_big_vidmem,
    v1_pte_vidmem, EvoAperture, EvoRuntimeState, EvoVpllCoeffs, GopTakeover, PreGspDisplayTopology,
    EVO_BAR1_TABLES_BYTES, EVO_BAR1_TABLES_OFFSET, EVO_INSTMEM_BYTES, MMU_CTRL_INVALIDATE_DONE, MMU_INVALIDATE_BAR1, REG_PBUS_BAR0_WINDOW,
    REG_PBUS_BAR1_BLOCK, REG_PBUS_BIND_STATUS, REG_PDISP_CHNCTL_BASE0, REG_PDISP_CHNCTL_CORE,
    REG_PDISP_CHNCTL_CURS0, REG_PDISP_CLIENT_ID_CORE, REG_PDISP_CLK_REM_SOR0,
    REG_PDISP_CLK_REM_VPLL0, REG_PDISP_DSI_INST_MEM0, REG_PDISP_DSI_RM_INTR_EN0_AWAKEN,
    REG_PDISP_DSI_RM_INTR_DISPATCH, REG_PDISP_DSI_RM_INTR_EN0_SV, REG_PDISP_DSI_RM_INTR_SV,
    REG_PDISP_DSI_SUPERVISOR_HEAD0,
    REG_PDISP_DSI_SUPERVISOR_MAIN,
    REG_PDISP_PBBASE_CORE, REG_PDISP_PBBASE_CORE_GP102, REG_PDISP_RG0_DPCA, REG_PDISP_SOR0_LANE_SEQ_CTL, REG_PDISP_SOR0_PLL0,
    REG_PDISP_SOR0_PLL1, REG_PDISP_SOR0_PLL2, REG_PDISP_SOR0_PLL3, REG_PDISP_SOR0_PWR,
    REG_PDISP_SUBDEV_CORE, REG_PDISP_USER_BASE, REG_PDISP_VPLL0_CFG, REG_PDISP_VPLL0_COEFF,
    REG_PDISP_VPLL0_SSD0, REG_PFB_PRI_MMU_CTRL, REG_PFB_PRI_MMU_INVALIDATE,
    REG_PFB_PRI_MMU_INVALIDATE_PDB, REG_PRAMIN_BASE,
};
use nv_rs_core::gpu::evo_v0205::{
    gp10x_sv3_or_route, gp10x_sv3_other_route, gp10x_tmds_link_route, gp10x_vpll_coeffs,
};
use nv_rs_core::gpu::legacy_hal::chip::ChipId;
use nv_rs_core::gpu::pmu_i2c::ReservedRange;
use nv_rs_core::gpu::registers::RegisterIo;

unsafe extern "C" {
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_get(pci: *mut c_void) -> bool;
    fn nv_rs_pci_put(pci: *mut c_void);
    fn nv_rs_pci_is_removed(pci: *mut c_void) -> bool;
}

static mut EVO_SLOTS: [EvoGpuSlot; MAX_EVO_GPUS] = [
    EvoGpuSlot::empty(),
    EvoGpuSlot::empty(),
    EvoGpuSlot::empty(),
    EvoGpuSlot::empty(),
];
static mut EVO_DISP_OBJS: [EvoDispObj; MAX_EVO_DISP_OBJS] = [EvoDispObj::empty(); MAX_EVO_DISP_OBJS];

const MAX_EVO_GPUS: usize = 4;
const MAX_EVO_DISP_OBJS: usize = 64;
const EVO_HW_CLIENT_ID: u32 = 1;
const MAX_BAR1_IDENTITY_BYTES: u64 = 256 * 1024 * 1024;
const NV_ERR_GENERIC: u32 = 0xffff;

#[derive(Clone, Copy)]
struct EvoDispObj {
    in_use: bool,
    h_client: u32,
    h_object: u32,
    gpu_id: u32,
}

impl EvoDispObj {
    const fn empty() -> Self {
        Self {
            in_use: false,
            h_client: 0,
            h_object: 0,
            gpu_id: 0,
        }
    }
}

struct EvoGpuSlot {
    owner_gpu_id: Option<u32>,
    topo: PreGspDisplayTopology,
    rt: EvoRuntimeState,
    pci: *mut c_void,
    bar1_attempted: bool,
    bar1_identity_bytes: u64,
    quiesce_pending: bool,
}

impl EvoGpuSlot {
    const fn empty() -> Self {
        Self {
            owner_gpu_id: None,
            topo: PreGspDisplayTopology::empty(),
            rt: EvoRuntimeState::empty(),
            pci: ptr::null_mut(),
            bar1_attempted: false,
            bar1_identity_bytes: 0,
            quiesce_pending: false,
        }
    }

    #[inline]
    fn in_use(&self) -> bool {
        self.owner_gpu_id.is_some()
            || self.topo.initialized
            || self.rt.active
            || self.quiesce_pending
            || !self.pci.is_null()
    }

    /// Whether this slot was torn down without a confirmed stop of its channels and still holds records of
    /// `h_client` (of `h_object`, if given). The hardware may still reach their memory, so a free must fail until
    /// `unregister_slot` or `configure_pre_gsp_display` has stopped the channels.
    fn quarantines(&self, h_client: u32, h_object: Option<u32>) -> bool {
        !self.rt.active && self.quiesce_pending && self.rt.holds_handles(h_client, h_object)
    }

    /// Drops the GOP takeover: the GPU's heads, SORs and outputs are ordinary ones from here on.
    fn end_gop_takeover(&mut self) {
        self.rt.set_gop_takeover(None);
        self.topo.gop_dp_mask = 0;
        self.topo.gop_sor_mask = 0;
    }
}

#[inline(never)]
unsafe fn slot_for_gpu_mut(gpu_id: u32) -> Option<&'static mut EvoGpuSlot> {
    unsafe {
        let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
        let mut i = 0usize;
        while i < MAX_EVO_GPUS {
            let s = &mut *base.add(i);
            if s.owner_gpu_id == Some(gpu_id) {
                return Some(s);
            }
            i += 1;
        }
        None
    }
}

/// The VRAM the display of `gpu_id` uses now: instance memory and BAR1 tables. A part it does not
/// have is empty. Nothing else may be placed there (`legacy_pmu_i2c_carve_constraints`).
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
pub(crate) unsafe fn vram_ranges(gpu_id: u32) -> [ReservedRange; 2] {
    // SAFETY: the lock above guards the slots.
    let (instmem, tables) = unsafe { slot_for_gpu_mut(gpu_id) }
        .map_or((0, 0), |slot| (slot.rt.instmem_phys, slot.rt.bar1_inst_phys));
    let range = |base: u64, bytes: u64| ReservedRange {
        base,
        bytes: if base != 0 { bytes } else { 0 },
    };
    [range(instmem, EVO_INSTMEM_BYTES), range(tables, EVO_BAR1_TABLES_BYTES)]
}

#[inline(never)]
unsafe fn alloc_slot_for_gpu_mut(gpu_id: u32) -> Option<&'static mut EvoGpuSlot> {
    unsafe {
        if let Some(existing) = slot_for_gpu_mut(gpu_id) {
            return Some(existing);
        }
        let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
        let mut i = 0usize;
        while i < MAX_EVO_GPUS {
            let s = &mut *base.add(i);
            if !s.in_use() {
                return Some(s);
            }
            i += 1;
        }
        None
    }
}

struct EvoPciBar0 {
    pci: *mut c_void,
}

impl RegisterIo for EvoPciBar0 {
    #[inline]
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut val = 0u32;
        let rc = unsafe { nv_rs_pci_read32(self.pci, u64::from(offset), &mut val) };
        if rc == 0 {
            Ok(val)
        } else {
            Err(NvStatus(0xffff))
        }
    }

    #[inline]
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let rc = unsafe { nv_rs_pci_write32(self.pci, u64::from(offset), value) };
        if rc == 0 {
            Ok(())
        } else {
            Err(NvStatus(0xffff))
        }
    }
}

#[inline(always)]
unsafe fn rd32(pci: *mut c_void, off: u32) -> u32 {
    let mut val = 0u32;
    let _ = unsafe { nv_rs_pci_read32(pci, u64::from(off), &mut val) };
    val
}

#[inline(always)]
unsafe fn wr32(pci: *mut c_void, off: u32, val: u32) {
    let _ = unsafe { nv_rs_pci_write32(pci, u64::from(off), val) };
}

#[inline(always)]
unsafe fn rd32_checked(pci: *mut c_void, off: u32) -> Result<u32, u32> {
    let mut val = 0u32;
    if unsafe { nv_rs_pci_read32(pci, u64::from(off), &mut val) } == 0 {
        Ok(val)
    } else {
        Err(NV_ERR_GENERIC)
    }
}

#[inline(always)]
unsafe fn wr32_checked(pci: *mut c_void, off: u32, val: u32) -> Result<(), u32> {
    if unsafe { nv_rs_pci_write32(pci, u64::from(off), val) } == 0 {
        Ok(())
    } else {
        Err(NV_ERR_GENERIC)
    }
}

/// Sets `bits` in a live channel's `CHNCTL` and reads it back. Returns `false` unless the readback
/// shows all of `verify` set. `verify` is the subset that must remain set: hardware does not keep
/// every written command bit (GP10x readback `0x2d0b00bb` after a write of `0x87` lacks `0x4`).
unsafe fn chnctl_or_verified(pci: *mut c_void, reg: u32, bits: u32, verify: u32) -> bool {
    unsafe {
        // SAFETY: `pci` is the live BAR0 token of the GPU whose display lock the caller holds; the
        // read-modify-write is checked at each step and nothing is written from a failed read.
        let Ok(v) = rd32_checked(pci, reg) else {
            return false;
        };
        if v == u32::MAX || wr32_checked(pci, reg, v | bits).is_err() {
            return false;
        }
        rd32_checked(pci, reg).is_ok_and(|b| b != u32::MAX && (b & verify) == verify)
    }
}

/// Polls `reg` until the bits in `mask` are all set (`want_set`) or all clear, at most 10 000
/// reads 1 us apart. Returns `false` on timeout or on a failed read.
unsafe fn poll_bits(pci: *mut c_void, reg: u32, mask: u32, want_set: bool) -> bool {
    unsafe {
        // SAFETY: `pci` is the live BAR0 token held by the caller under `nv_rs_rm_api_lock`; the
        // loop only reads `reg`.
        let mut t = 0u32;
        while t < 10_000 {
            match rd32_checked(pci, reg) {
                Err(_) => return false,
                Ok(v) if v != u32::MAX && ((v & mask) != 0) == want_set => return true,
                Ok(_) => {}
            }
            delay_us(1);
            t += 1;
        }
        false
    }
}

#[inline(always)]
fn delay_us(us: u32) {
    let _ = crate::scheduling::LinuxScheduling.delay_us(us);
}

/// Writes `words` sequentially to VIDMEM physical address `vram_addr` via `NV_PRAMIN` (`0x700000`),
/// saving and restoring `NV_PBUS_BAR0_WINDOW` (`0x1700`). Returns `Err` if any PCI MMIO write fails.
#[inline(never)]
unsafe fn pramin_write_words(pci: *mut c_void, vram_addr: u64, words: &[u32]) -> Result<(), u32> {
    unsafe {
        if words.is_empty() {
            return Ok(());
        }
        let saved_win = rd32_checked(pci, REG_PBUS_BAR0_WINDOW)?;
        let mut cur_win = u32::MAX;
        let mut result = Ok(());
        let mut i = 0usize;
        while i < words.len() {
            let addr = vram_addr + (i as u64) * 4;
            let win = (addr >> 16) as u32;
            if win != cur_win {
                if let Err(e) = wr32_checked(pci, REG_PBUS_BAR0_WINDOW, win)
                    .and_then(|()| rd32_checked(pci, REG_PBUS_BAR0_WINDOW).map(|_| ()))
                {
                    result = Err(e);
                    break;
                }
                cur_win = win;
            }
            let off = REG_PRAMIN_BASE + ((addr & 0xffff) as u32);
            if let Err(e) = wr32_checked(pci, off, words[i]) {
                result = Err(e);
                break;
            }
            i += 1;
        }
        let restore_res = wr32_checked(pci, REG_PBUS_BAR0_WINDOW, saved_win)
            .and_then(|()| rd32_checked(pci, REG_PBUS_BAR0_WINDOW).map(|_| ()));
        result.and(restore_res)
    }
}

/// Zeros `byte_len` (multiple of 4) bytes of VIDMEM at `vram_addr` via `NV_PRAMIN`.
#[inline(never)]
unsafe fn pramin_zero_vram(pci: *mut c_void, vram_addr: u64, byte_len: u64) -> Result<(), u32> {
    unsafe {
        let saved_win = rd32_checked(pci, REG_PBUS_BAR0_WINDOW)?;
        let mut cur_win = u32::MAX;
        let mut result = Ok(());
        let mut off_bytes = 0u64;
        while off_bytes < byte_len {
            let addr = vram_addr + off_bytes;
            let win = (addr >> 16) as u32;
            if win != cur_win {
                if let Err(e) = wr32_checked(pci, REG_PBUS_BAR0_WINDOW, win)
                    .and_then(|()| rd32_checked(pci, REG_PBUS_BAR0_WINDOW).map(|_| ()))
                {
                    result = Err(e);
                    break;
                }
                cur_win = win;
            }
            let off = REG_PRAMIN_BASE + ((addr & 0xffff) as u32);
            if let Err(e) = wr32_checked(pci, off, 0) {
                result = Err(e);
                break;
            }
            off_bytes += 4;
        }
        let restore_res = wr32_checked(pci, REG_PBUS_BAR0_WINDOW, saved_win)
            .and_then(|()| rd32_checked(pci, REG_PBUS_BAR0_WINDOW).map(|_| ()));
        result.and(restore_res)
    }
}

/// Programs a Maxwell GMMU V1 1:1 BAR1 identity mapping `[0..mapped)` -> VIDMEM `[0..mapped)`
/// using big pages (`128 KiB` or `64 KiB` per `NV_PFB_PRI_MMU_CTRL[11]/[0]`) placed at top of VRAM.
#[inline(never)]
unsafe fn setup_maxwell_bar1(
    pci: *mut c_void,
    rt: &mut EvoRuntimeState,
    bar1_attempted: &mut bool,
    bar1_identity_bytes: &mut u64,
    chip: ChipId,
    vram_bytes: u64,
    bar1_size: u64,
) {
    unsafe {
        *bar1_attempted = true;
        *bar1_identity_bytes = 0;
        let mapped = bar1_size.min(MAX_BAR1_IDENTITY_BYTES);
        if vram_bytes < 0x2000_0000 || mapped < 0x0800_0000 {
            return;
        }
        let mmu_ctrl = rd32(pci, REG_PFB_PRI_MMU_CTRL);
        if (mmu_ctrl >> 20) == 0xbad || mmu_ctrl == u32::MAX {
            return;
        }
        // On Maxwell2 (`GM200+`), `NV_PFB_PRI_MMU_CTRL[11]` (`0x800`, `USE_PDB_BIG_PAGE_SIZE`)
        // selects per-VAS big page size from `RAMIN+0x200[11]` (`0 = 128 KiB`, `1 = 64 KiB`),
        // ignoring legacy `NV_PFB_PRI_MMU_CTRL[0]`. Since `v1_inst_block_words` leaves bit 11 = 0,
        // use 128 KiB big pages whenever bit 11 of `MMU_CTRL` is set.
        let use_pdb_big_page_size = (mmu_ctrl & 0x800) != 0;
        let big_page_shift: u32 = if !use_pdb_big_page_size && (mmu_ctrl & 1) != 0 {
            16
        } else {
            17
        };
        let page_bytes = 1u64 << big_page_shift;
        let pde_span: u64 = 128 * 1024 * 1024; // 128 MiB per Maxwell V1 PDE
        let entries_per_pde = (pde_span / page_bytes) as usize;
        let num_pdes = ((mapped + pde_span - 1) / pde_span).min(2) as usize;

        // Near the top of VRAM (well outside [0..256 MiB) framebuffer space).
        let base = evo_vram_base(chip, vram_bytes) + EVO_BAR1_TABLES_OFFSET;
        let inst_phys = base;
        let pdb_phys = base + 0x1000;
        let pt_base = base + 0x4000; // 16 KiB stride per PT (covers both 8K and 16K PTs)

        if pramin_zero_vram(pci, inst_phys, 0x2000).is_err() {
            return;
        }

        // Populate big-page PTs and PDEs.
        let saved_win = rd32(pci, REG_PBUS_BAR0_WINDOW);
        let mut cur_win = u32::MAX;
        let mut pde_idx = 0usize;
        while pde_idx < num_pdes {
            let pt_phys = pt_base + (pde_idx as u64) * 0x4000;
            let mut e = 0usize;
            while e < entries_per_pde {
                let pa = (pde_idx as u64) * pde_span + (e as u64) * page_bytes;
                let pte = v1_pte_vidmem(pa, true);
                let addr = pt_phys + (e as u64) * 8;
                let win = (addr >> 16) as u32;
                if win != cur_win {
                    wr32(pci, REG_PBUS_BAR0_WINDOW, win);
                    let _ = rd32(pci, REG_PBUS_BAR0_WINDOW);
                    cur_win = win;
                }
                let off = REG_PRAMIN_BASE + ((addr & 0xffff) as u32);
                wr32(pci, off, pte[0]);
                wr32(pci, off + 4, pte[1]);
                e += 1;
            }
            let pde = v1_pde_big_vidmem(pt_phys);
            let pde_addr = pdb_phys + (pde_idx as u64) * 8;
            let win = (pde_addr >> 16) as u32;
            if win != cur_win {
                wr32(pci, REG_PBUS_BAR0_WINDOW, win);
                let _ = rd32(pci, REG_PBUS_BAR0_WINDOW);
                cur_win = win;
            }
            let off = REG_PRAMIN_BASE + ((pde_addr & 0xffff) as u32);
            wr32(pci, off, pde[0]);
            wr32(pci, off + 4, pde[1]);
            pde_idx += 1;
        }
        wr32(pci, REG_PBUS_BAR0_WINDOW, saved_win);
        let _ = rd32(pci, REG_PBUS_BAR0_WINDOW);

        // Write V1 instance block (+0x200..+0x20c).
        let inst_words = v1_inst_block_words(pdb_phys, mapped);
        if pramin_write_words(pci, inst_phys + 0x200, &inst_words).is_err() {
            return;
        }

        // Bind BAR1 instance block and poll NV_PBUS_BIND_STATUS.
        wr32(pci, REG_PBUS_BAR1_BLOCK, bar1_block_bind_vidmem(inst_phys));
        let mut bind_ok = false;
        let mut tries = 0u32;
        while tries < 1000 {
            if (rd32(pci, REG_PBUS_BIND_STATUS) & 0x3) == 0 {
                bind_ok = true;
                break;
            }
            delay_us(10);
            tries += 1;
        }
        if !bind_ok {
            if !unbind_maxwell_bar1_checked(pci) {
                rt.bar1_bound = true;
                rt.bar1_inst_phys = inst_phys;
                rt.bar1_pdb_phys = pdb_phys;
            }
            return;
        }

        // Flush Maxwell MMU TLB for BAR1 PDB.
        wr32(
            pci,
            REG_PFB_PRI_MMU_INVALIDATE_PDB,
            mmu_invalidate_pdb_vidmem(pdb_phys),
        );
        wr32(pci, REG_PFB_PRI_MMU_INVALIDATE, MMU_INVALIDATE_BAR1);
        let mut inv_ok = false;
        tries = 0;
        while tries < 1000 {
            if (rd32(pci, REG_PFB_PRI_MMU_CTRL) & MMU_CTRL_INVALIDATE_DONE) != 0 {
                inv_ok = true;
                break;
            }
            delay_us(10);
            tries += 1;
        }
        if !inv_ok {
            if !unbind_maxwell_bar1_checked(pci) {
                rt.bar1_bound = true;
                rt.bar1_inst_phys = inst_phys;
                rt.bar1_pdb_phys = pdb_phys;
            }
            return;
        }

        rt.bar1_bound = true;
        rt.bar1_inst_phys = inst_phys;
        rt.bar1_pdb_phys = pdb_phys;
        *bar1_identity_bytes = mapped;
    }
}

/// The GPU behind `pci` is Pascal (GP10x), from its live `NV_PMC_BOOT_0`.
#[inline(always)]
unsafe fn is_pascal(pci: *mut c_void) -> bool {
    unsafe { family_from_boot0(rd32(pci, 0)) == ArchFamily::Pascal }
}

/// `NV_PDISP_EXCEPT(chn)` of the display in `pci`: `0x6101f0 + chn*0xc` up to GM20x, moved to
/// `0x6111f0 + chn*0xc` on GP102+ (nouveau `gp102_disp_intr_error`).
#[inline(always)]
unsafe fn channel_exception_reg(pci: *mut c_void, chn_num: u32) -> u32 {
    let pascal = unsafe { is_pascal(pci) };
    (if pascal { 0x6111f0 } else { 0x6101f0 }) + chn_num * 0x0c
}

/// Clears any pending EVO channel exception via `NV_PDISP_EXCEPT(chn)`:
/// `_nv023653rm` writes `RESTART_TRIGGER (0x8000_0000) | RESTART_MODE_SKIP (1 << 28)`.
#[inline(never)]
unsafe fn clear_channel_exception(pci: *mut c_void, chn_num: u32) {
    unsafe {
        if chn_num > 16 {
            return;
        }
        let exc_reg = channel_exception_reg(pci, chn_num);
        let intr_bit = 1u32 << chn_num;
        // GP10x: stock writes the restart only from the exception handler, once the channel's
        // exception has fired (0x61009c bit chn). Written with nothing pending, the strobe stays
        // latched while exception reporting is off (GTX 1060 boot display: 0x6111fc reads
        // 0x9000_013c after the init quiesce of Base 0).
        if is_pascal(pci) && rd32(pci, 0x61009c) & intr_bit == 0 {
            return;
        }
        wr32(pci, 0x61009c, intr_bit);
        wr32(pci, exc_reg, 0x9000_0000);
        let mut tries = 0u32;
        while tries < 200 {
            if (rd32(pci, exc_reg) & 0x8000_0000) == 0 {
                break;
            }
            delay_us(10);
            tries += 1;
        }
        wr32(pci, 0x61009c, intr_bit);
    }
}

/// Last (channel << 16 | CHNCTL state) reported by `note_quiesce_failure`, so the client-free
/// retries in `kms_close_device` log each distinct stuck state once.
static mut LAST_QUIESCE_FAILURE: u32 = u32::MAX;

/// 0x4556_000a: a channel that did not reach DEALLOC. Values: channel << 16 | state, then
/// CHNCTL, the supervisor status (0x6100ac) and the channel's exception register.
unsafe fn note_quiesce_failure(pci: *mut c_void, chnctl_reg: u32, chn_num: u32) {
    unsafe {
        let ctl = rd32(pci, chnctl_reg);
        let key = (chn_num << 16) | ((ctl >> 16) & 0x1f);
        let last = ptr::addr_of_mut!(LAST_QUIESCE_FAILURE);
        if ptr::read_volatile(last) == key {
            return;
        }
        ptr::write_volatile(last, key);
        display_note(pci, 0x4556_000a, key);
        display_note(pci, 0x4556_000a, ctl);
        display_note(pci, 0x4556_000a, rd32(pci, REG_PDISP_DSI_RM_INTR_SV));
        display_note(pci, 0x4556_000a, rd32(pci, channel_exception_reg(pci, chn_num)));
    }
}

/// Quiesces an EVO display channel to `DEALLOC (0)` using `_nv022668rm` TRASH_AND_ABORT bits
/// while clearing any stalled Supervisor (`0x6101d0`) or Exception (`0x6101f0`) halts.
/// Quiesces an EVO channel to `DEALLOC` (0) using `TRASH_AND_ABORT` and returns `true` only
/// when hardware status is verified back in `DEALLOC`/idle via checked BAR0 readback.
///
/// `gop_takeover`: this GPU's Core was taken over from the GOP (`EvoRuntimeState::
/// gop_core_in_place`). Stock only reads SUPERVISOR_MAIN `0x6101d0` / `0x6101d4 + head*0x800`
/// there (static analysis, `_nv024208rm`), so they are not written; every other GPU keeps the
/// existing behaviour.
#[inline(never)]
unsafe fn quiesce_channel(
    pci: *mut c_void,
    chnctl_reg: u32,
    chn_num: u32,
    is_core: bool,
    is_dma: bool,
    gop_takeover: bool,
) -> bool {
    unsafe {
        if !is_dma {
            if wr32_checked(pci, chnctl_reg, 0).is_err() {
                return false;
            }
            // GP10x keeps CHNCTL bit 7 set on a deallocated PIO channel (CursorImm reads
            // 0x0000_0084 after the free on a Quadro P400), so only the status field [17:16]
            // means busy there, as in nouveau's gf119_disp_pioc_fini (used for GP102+).
            let busy = if is_pascal(pci) {
                0x0003_0000
            } else {
                0x0003_0080
            };
            let mut tries = 0u32;
            while tries < 200 {
                if rd32_checked(pci, chnctl_reg).is_ok_and(|v| (v & busy) == 0) {
                    return true;
                }
                delay_us(10);
                tries += 1;
            }
            note_quiesce_failure(pci, chnctl_reg, chn_num);
            return false;
        }
        // Stock never writes SUPERVISOR_MAIN/HEAD on the GP10x GOP-takeover path.
        let sv_poke = !gop_takeover;
        // Clear any stuck exception or halted supervisor first so hardware can advance into shutdown.
        clear_channel_exception(pci, chn_num);
        if sv_poke {
            resume_supervisor(pci);
        }
        // `_nv022668rm`: Core uses 0x4b00 (TRASH_AND_ABORT | IGNORE_PI | IGNORE_FLIPLOCK | IGNORE_INTERLOCK),
        // Base/Overlay uses 0x4f00. Apply TRASH_AND_ABORT first while keeping ALLOC/CONNECT so an active
        // or halted channel drains to IDLE/EMPTY, then clear ALLOC/CONNECT to reach DEALLOC (0).
        let trash = if is_core { 0x0000_4b00 } else { 0x0000_4f00 };
        if rd32_checked(pci, chnctl_reg).is_ok_and(|v| ((v >> 16) & 0x1f) != 0) {
            wr32(pci, chnctl_reg, trash | 0x3);
            let mut drain = 0u32;
            while drain < 400 {
                let sv = rd32(pci, REG_PDISP_DSI_RM_INTR_SV);
                if (sv & 0x7) != 0 {
                    wr32(pci, REG_PDISP_DSI_RM_INTR_SV, sv & 0x7);
                    if sv_poke {
                        resume_supervisor(pci);
                    }
                }
                if (rd32(pci, 0x61009c) & (1u32 << chn_num)) != 0 {
                    clear_channel_exception(pci, chn_num);
                }
                if let Ok(v) = rd32_checked(pci, chnctl_reg) {
                    let st = (v >> 16) & 0x1f;
                    if st == 0 || st == 0x0a || st == 0x0b || st == 0x0c {
                        break;
                    }
                }
                delay_us(50);
                drain += 1;
            }
        }
        if wr32_checked(pci, chnctl_reg, trash).is_err() {
            return false;
        }
        let mut dealloc_ok = false;
        let mut tries = 0u32;
        while tries < 2000 {
            let sv = rd32(pci, REG_PDISP_DSI_RM_INTR_SV);
            if (sv & 0x7) != 0 {
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, sv & 0x7);
                if sv_poke {
                    resume_supervisor(pci);
                }
            } else if sv_poke && (tries == 20 || tries == 100 || tries == 400) {
                // Unstick a supervisor halt whose status bit in 0x6100ac was already cleared.
                let mut h = 0u32;
                while h < 4 {
                    wr32(pci, REG_PDISP_DSI_SUPERVISOR_HEAD0 + h * 0x800, 0);
                    h += 1;
                }
                wr32(
                    pci,
                    REG_PDISP_DSI_SUPERVISOR_MAIN,
                    if tries >= 400 { 0x9000_0000 } else { 0x8000_0000 },
                );
                clear_channel_exception(pci, chn_num);
            }
            if (rd32(pci, 0x61009c) & (1u32 << chn_num)) != 0 {
                clear_channel_exception(pci, chn_num);
            }
            if rd32_checked(pci, chnctl_reg).is_ok_and(|v| ((v >> 16) & 0x1f) == 0) {
                dealloc_ok = true;
                break;
            }
            delay_us(50);
            tries += 1;
        }
        if dealloc_ok {
            let _ = wr32_checked(pci, chnctl_reg, 0);
        } else {
            note_quiesce_failure(pci, chnctl_reg, chn_num);
        }
        dealloc_ok
    }
}

/// Initializes EVO v02_05 Display Instance Memory (32 KiB, 64 KiB aligned) in top of VRAM.
/// Pascal GP102+ display software-capability init, as stock 580.196.07 does at RM init on a
/// Quadro P400 that the system BIOS never initialised (`[T]` BAR0 trace, VFIO guest):
/// `SYS_CAP 0x6101a0 <- 0x612004`, per SOR `0x6301c4 <- 0x61c000`, per PIOR-like unit
/// `0x6101c8 = 0x100`, per head `HEAD_CAP 0x6101b4..bc <- 0x616104..0c` (no half swap, unlike
/// GM200), `0x610684 = 0x85`, `0x616124 = 0`, `0x610038 = 0x78`, plus the cleared misc state.
///
/// `gop_takeover`: `pascal_gop_takeover` found the Core armed by the GOP (GTX 1060 as boot
/// display: state 5 at load). That path writes only the capability shadows (`SYS_CAP`,
/// `0x6301c4`, `0x6101c8`, `HEAD_CAP`) and keeps every other register at the GOP's value.
/// Stock (static analysis) clears `0x625010` bit 0 only on an output reconfiguration, which gates
/// the live display's method engine off; `0x610020`/`0x610024` are registry-driven mode masks and
/// `0x6194e8`/`0x6101a4`/`0x6101a8` saved head state, both already carrying the GOP's values; the
/// display PLLs must not be re-tuned under a live head. Observed on GTX 1060 (GP106) as boot
/// display: the full cold write set halts Core execution; the capability copies alone give a
/// clean UPDATE and the modeset that follows works. SOR power-up moves to the supervisor-2 step
/// on that path (`pascal_sor_power_up`). Returns `false`, with the capabilities unset, when the
/// hardware ones cannot be read.
#[must_use]
unsafe fn init_pascal_sw_caps(pci: *mut c_void, gop_takeover: bool) -> bool {
    unsafe {
        let mut h = 0u32;
        if !gop_takeover {
            wr32(pci, 0x625010, 0);
            while h < 4 {
                wr32(pci, 0x610020 + h * 0x800, 0);
                h += 1;
            }
            wr32(pci, 0x610024, 0);
            wr32(pci, 0x6194e8, 0);
            wr32(pci, 0x6101a4, 0);
            wr32(pci, 0x6101a8, 0);
        }
        let sys_cap = rd32(pci, 0x612004);
        if sys_cap == 0 || sys_cap == u32::MAX {
            return false;
        }
        let mut s = 0u32;
        while s < 4 {
            wr32(pci, 0x6101a0, sys_cap);
            wr32(pci, 0x6301c4 + s * 0x800, rd32(pci, 0x61c000 + s * 0x800));
            s += 1;
        }
        let mut p = 0u32;
        while p < 3 {
            wr32(pci, 0x6101a0, sys_cap);
            wr32(pci, 0x6101c8 + p * 0x800, 0);
            wr32(pci, 0x6101c8 + p * 0x800, 0x100);
            p += 1;
        }
        h = 0;
        while h < 4 {
            let hb = h * 0x800;
            let mut r = 0u32;
            while r < 3 {
                wr32(pci, 0x6101b4 + hb + r * 4, rd32(pci, 0x616104 + hb + r * 4));
                r += 1;
            }
            wr32(pci, 0x6101a0, sys_cap);
            if !gop_takeover {
                wr32(pci, 0x610684 + hb, 0x85);
                wr32(pci, 0x616124 + hb, 0);
            }
            h += 1;
        }
        if gop_takeover {
            return true;
        }
        h = 0;
        while h < 4 {
            wr32(pci, 0x610038 + h * 0x800, 0x78);
            h += 1;
        }
        wr32(pci, 0x619494, 8);
        // Stock display state load also brings up two PLLs at 0xe808/0xe828 in steps and
        // sets the pad block 0xe600..0xe61c / 0xe1b8 / 0xe2f0..f4 (P400 trace).
        wr32(pci, 0xe1b4, 0);
        let mut v = rd32(pci, 0xe808);
        if v != u32::MAX && v >> 20 != 0xbad {
            v |= 0x0080_0000;
            wr32(pci, 0xe808, v);
            v |= 0x0040_0000;
            wr32(pci, 0xe808, v);
            delay_us(20);
            v |= 0x0200_0000;
            wr32(pci, 0xe808, v);
            v |= 0x0100_0000;
            wr32(pci, 0xe808, v);
            delay_us(20);
            let mut w = rd32(pci, 0xe828) | 0x0080_0000;
            wr32(pci, 0xe828, w);
            w |= 0x0040_0000;
            wr32(pci, 0xe828, w);
            delay_us(20);
            wr32(pci, 0xe828, rd32(pci, 0xe828) | 0x0100_0000);
            pascal_pad_cycle(pci);
        }
        // Stock (P400 trace, display state load and again before its modeset) switches a
        // display clock: 0xeac4 low bits 1 -> 6, 0xeac0 enable bits 1:0 = 3, 0xe8c0 = 0,
        // 0xeb80 select 1 -> 0 -> 2, 0xe9a0 = 0x1000_0000. Without it nvdriver's heads flicker
        // at 119/135/146.25 MHz on a P400 + ASUS VA24E (stock: steady, identical VPLL).
        let eac4 = rd32(pci, 0xeac4);
        if eac4 != u32::MAX && eac4 >> 20 != 0xbad {
            wr32(pci, 0xeac4, (eac4 & !0x7) | 0x6);
            wr32(pci, 0xeac0, (rd32(pci, 0xeac0) & !0x3) | 0x3);
            delay_us(50);
            wr32(pci, 0xe8c0, 0);
            let sel = rd32(pci, 0xeb80) & !0x7;
            wr32(pci, 0xeb80, sel | 1);
            wr32(pci, 0xeb80, sel);
            delay_us(20);
            wr32(pci, 0xeb80, sel | 2);
            wr32(pci, 0xe9a0, 0x1000_0000);
        }
        display_note(pci, 0x4556_0006, rd32(pci, 0xeb80));
        display_note(pci, 0x4556_0003, rd32(pci, 0xe808));
        display_note(pci, 0x4556_0004, rd32(pci, 0xe828));
        // Stock then (RM state load): 0x6100b8 bit 9 off, 0x610168 = 0x200, every SOR to
        // NORMAL power-up (0x8000_0001 -> reads 0x1000_0001), 0x624800 bit 1 off.
        wr32(pci, 0x6100b8, rd32(pci, 0x6100b8) & !0x200);
        wr32(pci, 0x610108, 0);
        wr32(pci, 0x610168, 0x200);
        let mut s = 0u32;
        while s < 4 {
            wr32(pci, 0x61c004 + s * 0x800, 0x8000_0001);
            let mut t = 0;
            while t < 100 && rd32(pci, 0x61c004 + s * 0x800) & 0x8000_0000 != 0 {
                delay_us(10);
                t += 1;
            }
            s += 1;
        }
        wr32(pci, 0x624800, rd32(pci, 0x624800) & !0x2);
        // Per-head interrupt enable bit 6, set by stock right after the Core channel connects.
        h = 0;
        while h < 4 {
            wr32(pci, 0x6100c0 + h * 0x800, rd32(pci, 0x6100c0 + h * 0x800) | 0x40);
            h += 1;
        }
        true
    }
}

/// Pad block refresh stock runs at display init and again during SV2 (P400 trace):
/// `0xe610/0xe61c` low nibble `a`, `0xe1b8` bits 24:23 off, `0xe2f0/f4` rewrite,
/// `0xe600` bits 22:21/6:5 off, then `0xe610/0xe61c` low nibble `f`.
unsafe fn pascal_pad_cycle(pci: *mut c_void) {
    unsafe {
        for r in [0xe610u32, 0xe61c] {
            wr32(pci, r, (rd32(pci, r) & !0xf) | 0xa);
        }
        wr32(pci, 0xe1b8, rd32(pci, 0xe1b8) & !0x0180_0000);
        rmw_same(pci, 0xe2f0);
        rmw_same(pci, 0xe2f4);
        wr32(pci, 0xe600, rd32(pci, 0xe600) & !0x0060_0060);
        for r in [0xe610u32, 0xe61c] {
            wr32(pci, r, rd32(pci, r) | 0xf);
        }
    }
}

/// Takeover of a display the VBIOS/UEFI GOP left running. Observed on GTX 1060 (GP106) as boot
/// display: `CHNCTL_CORE` reads `0x0d0500a9` (state 5, allocated and connected) before load, and
/// tearing that Core down first (TRASH_AND_ABORT, DEALLOC) leaves the following Core alloc stuck
/// in state `0x09`.
///
/// Stock (static analysis) does not tear the GOP's Core down; it modifies `CHNCTL` in place from
/// state 5 (`alloc_channel` does that for the Core when `gop_core_in_place` is set). Here, on an
/// armed Core (`STATE = CHNCTL[20:16] != 0`), the GOP's heads, SORs and scanout are recorded
/// (`pascal_record_gop_scanout`) and the pending INTR_SV / INTR_DISPATCH bits are acknowledged
/// write-1-to-clear (`pascal_ack_disp_intr`). Returns this GPU's takeover record when its Core
/// was GOP-armed (`core_left_for_takeover`), `None` otherwise; the caller keeps it in this GPU's
/// slot only.
unsafe fn pascal_gop_takeover(pci: *mut c_void) -> Option<GopTakeover> {
    unsafe {
        if !core_left_for_takeover(rd32(pci, REG_PDISP_CHNCTL_CORE)) {
            return None;
        }
        let rec = pascal_record_gop_scanout(pci);
        let _ = pascal_ack_disp_intr(pci);
        Some(rec)
    }
}

/// `CHNCTL_CORE[20:16]` of a Core the GOP left running: state 5 (`0x0d0500a9` on GTX 1060 before
/// any driver load).
const CORE_STATE_GOP: u32 = 0x05;
/// `CHNCTL_CORE[20:16]` of a Core an earlier load handed back in place (nvdriver/nvdriver#1852,
/// `0x2d0b02bb` on GTX 1060); the next load takes it over like the GOP's.
const CORE_STATE_HANDED_BACK: u32 = 0x0b;

/// The Core reads a state a takeover can start from: the GOP's or an in-place hand-back. Any
/// other nonzero state is left over from an earlier load and goes through the cold quiesce: on
/// GTX 1060, a Core stuck in state 9 (`0xc8094b88`, after an unload that followed a cold reload)
/// was taken for the GOP's, the four base channel allocations then stalled in state 2
/// (`0xc0024f88`), and the next modeset disable hit supervisor timeouts.
fn core_left_for_takeover(core: u32) -> bool {
    if core == u32::MAX {
        return false;
    }
    let state = (core >> 16) & 0x1f;
    state == CORE_STATE_GOP || state == CORE_STATE_HANDED_BACK
}

/// Records what the GOP left running before anything is reprogrammed: the heads and SORs it
/// owns (armed `SOR_SET_CONTROL` owner masks 3:0; the Core ARM state reads at `0x640000 +
/// method`), the SORs among them armed for DP (protocol 11:8 `DP_A` / `DP_B`, the layout the
/// NV987D modeset writes) and the end of those heads' core surfaces in VRAM. Observed on GTX 1060 (GP106) as boot
/// display: GOP head 0 `HEAD_SET_OFFSET` 0, `SIZE` `0x0320_0500` (1280x800), `STORAGE`
/// `0x0100_2000` (pitch layout, 0x20 * 256 = 8192 bytes per line); a framebuffer allocated at
/// VRAM 0 overwrote the DP console and one placed above this end did not, so display
/// allocations stay clear of the GOP heads' active scanout. Fields per `cl987d.h`:
/// `HEAD_SET_OFFSET` in 256-byte units, `HEAD_SET_SIZE_HEIGHT` 31:16, `HEAD_SET_STORAGE_PITCH`
/// 20:8 (bytes / 256 for pitch layout, 64-byte GOB columns for block-linear), `BLOCK_HEIGHT` 3:0
/// (8-row GOBs), `MEMORY_LAYOUT` 24.
unsafe fn pascal_record_gop_scanout(pci: *mut c_void) -> GopTakeover {
    // SAFETY: `pci` is a live BAR0 token held by the caller under `nv_rs_rm_api_lock`; only reads
    // of display registers are made here.
    unsafe {
        let mut heads = 0u32;
        let mut sors = 0u32;
        let mut dp_sors = 0u32;
        let mut s = 0u32;
        while s < 4 {
            let ctl = rd32(pci, 0x640200 + s * 0x20);
            if ctl != u32::MAX && ctl & 0xf != 0 {
                heads |= ctl & 0xf;
                sors |= 1 << s;
                let proto = (ctl >> 8) & 0xf;
                if proto == SOR_PROTOCOL_DP_A || proto == SOR_PROTOCOL_DP_B {
                    dp_sors |= 1 << s;
                }
            }
            s += 1;
        }
        let mut end = 0u64;
        let mut h = 0u32;
        while h < 4 {
            if heads & (1 << h) != 0 {
                let hb = h * 0x300;
                let offset = u64::from(rd32(pci, 0x640460 + hb)) << 8;
                let height = u64::from(rd32(pci, 0x640468 + hb) >> 16);
                let storage = rd32(pci, 0x64046c + hb);
                let pitch_field = u64::from((storage >> 8) & 0x1fff);
                let bytes = if storage & 0x0100_0000 != 0 {
                    pitch_field * 256 * height
                } else {
                    let rows = 8u64 << (storage & 0xf).min(5);
                    pitch_field * 64 * height.div_ceil(rows) * rows
                };
                end = end.max(offset + bytes);
            }
            h += 1;
        }
        let end = (end + 0xf_ffff) & !0xf_ffff;
        // The pad macro the GOP routed to its SOR: `CLK_REM_LINK_CTRL` `0x612308 + macro *
        // 0x100` (+0x80 link B), route byte = SOR + 1 (`gp10x_tmds_link_route`; observed on
        // GTX 1060 as boot display: `0x612508 = 0x703` = macro 2, link A, SOR2).
        let mut pad = 0u32;
        let mut m = 0u32;
        while m < 4 && pad == 0 {
            let mut l = 0u32;
            while l < 2 {
                let route = rd32(pci, 0x612308 + m * 0x100 + l * 0x80) & 0xf;
                if route != 0 && route <= 4 && sors & (1 << (route - 1)) != 0 {
                    pad = m + 1;
                }
                l += 1;
            }
            m += 1;
        }
        GopTakeover {
            heads,
            sors,
            dp_sors,
            fb_end: end,
            dpys: 0,
            pad,
        }
    }
}

/// GOP takeover: the lowest VRAM address display allocations on `gpu_id` may use (0 without a
/// takeover on that GPU).
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
pub(crate) unsafe fn pascal_gop_fb_reserve(gpu_id: u32) -> u64 {
    unsafe { slot_for_gpu_mut(gpu_id).map_or(0, |s| s.rt.gop_fb_reserve()) }
}

/// GOP takeover: heads the GOP drives on `gpu_id` (bit per head); 0 without a takeover there.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
pub(crate) unsafe fn pascal_gop_heads(gpu_id: u32) -> u32 {
    unsafe { slot_for_gpu_mut(gpu_id).map_or(0, |s| s.rt.gop_heads()) }
}

/// GOP takeover: the native DP output (dpy bit = DCB output index) the GOP lit
/// (`PreGspDisplayTopology::gop_dp_outputs`: DCB OR mask names a GOP SOR armed for DP, CCB AUX
/// pad is the pad macro the GOP routed to its SOR). Observed on GTX 1060 (GP106) as boot
/// display: SOR2 `0x801` = DP on head 0, pad macro 2, DCB output 3 (AUX 2); the OR mask alone
/// also matches DCB output 1 (mask `0xa`). The output is driven in place on the GOP's head
/// (stock, static analysis: an offset + ctxdma change on that head is a plain flip). 0 without a
/// takeover or without exactly one match.
fn pascal_gop_dp_outputs(rt: &EvoRuntimeState, topo: &PreGspDisplayTopology) -> u32 {
    rt.gop_takeover().map_or(0, |gop| topo.gop_dp_outputs(gop))
}

/// GOP takeover: dpy bits of the DP outputs the GOP lit on `gpu_id` (`pascal_gop_dp_outputs`);
/// 0 without a takeover there.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
pub(crate) unsafe fn pascal_gop_dpys(gpu_id: u32) -> u32 {
    unsafe { slot_for_gpu_mut(gpu_id).map_or(0, |s| s.rt.gop_dpys()) }
}

/// GOP takeover: powers up `sor` before the modeset that attaches it. The cold path does this for
/// every SOR in `init_pascal_sw_caps`; the takeover skips that block, and a SOR the GOP left off
/// (`0x61c004` = `0x1000_0000`) stays dark (observed on GTX 1060 as boot display: HDMI dark
/// without it, lit with it). Stock's SOR pad power-up (static analysis), `soff = sor * 0x800`:
/// `0x61c040 = 0x8000`, `0x61c060 = 0x28000`, RMW `0x61c030 = (cur & 0xbfff_000f) | 0x8800`,
/// RMW `0x61c004 = (cur & !0x1_0000) | 0x8000_0001`, then poll `0x61c004` bit 31 clear (stock
/// budget `0x5bb`; here 100 ms). Only on a GPU with a takeover (`rt`); a SOR the GOP drives
/// is never touched (`GopTakeover::sors`). Returns `false` when an access failed (a failed or
/// all-ones read is never taken as the cleared trigger, and nothing is written from it) or the
/// trigger bit did not clear in time.
unsafe fn pascal_sor_power_up(pci: *mut c_void, rt: &EvoRuntimeState, sor: u32) -> bool {
    // SAFETY: `pci` is a live BAR0 token held by the caller under `nv_rs_rm_api_lock`; every access
    // is a checked read or write and a failed read is never written back.
    unsafe {
        if rt.gop_takeover().is_none() || sor >= 4 || rt.gop_owns_sor(sor) {
            return true;
        }
        let sb = sor * 0x800;
        let rd = |off: u32| rd32_checked(pci, off).ok().filter(|&v| v != u32::MAX);
        if wr32_checked(pci, 0x61c040 + sb, 0x8000).is_err()
            || wr32_checked(pci, 0x61c060 + sb, 0x28000).is_err()
        {
            return false;
        }
        let Some(v) = rd(0x61c030 + sb) else {
            return false;
        };
        if wr32_checked(pci, 0x61c030 + sb, (v & 0xbfff_000f) | 0x8800).is_err() {
            return false;
        }
        let Some(v) = rd(0x61c004 + sb) else {
            return false;
        };
        if wr32_checked(pci, 0x61c004 + sb, (v & !0x1_0000) | 0x8000_0001).is_err() {
            return false;
        }
        let mut t = 0u32;
        while t < 20_000 {
            match rd(0x61c004 + sb) {
                None => return false,
                Some(v) if v & 0x8000_0000 == 0 => return true,
                Some(_) => {}
            }
            delay_us(5);
            t += 1;
        }
        false
    }
}

/// Stock (static analysis, `_nv024675rm`): the pending INTR_DISPATCH (`0x610088`) and INTR_SV
/// (`0x6100ac`) bits are acknowledged write-1-to-clear with the value read. Returns the values
/// acked.
unsafe fn pascal_ack_disp_intr(pci: *mut c_void) -> (u32, u32) {
    unsafe {
        let disp = rd32(pci, REG_PDISP_DSI_RM_INTR_DISPATCH);
        let sv = rd32(pci, REG_PDISP_DSI_RM_INTR_SV);
        if sv != 0 && sv != u32::MAX {
            wr32(pci, REG_PDISP_DSI_RM_INTR_SV, sv);
        }
        if disp != 0 && disp != u32::MAX {
            wr32(pci, REG_PDISP_DSI_RM_INTR_DISPATCH, disp);
        }
        (sv, disp)
    }
}

unsafe fn display_note(pci: *mut c_void, code: u32, value: u32) {
    unsafe extern "C" {
        fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    }
    unsafe { nv_rs_bringup_note(pci, code, value) };
}

/// Pascal (MMU v2) BAR1 identity map for CPU framebuffer access: BAR1 VA `[0, n)` -> VRAM
/// `[0, n)`, `n = min(BAR1, 256 MiB)`, 64 KiB pages. Only when BAR1 is unbound (the legacy
/// runtime binds a USERD BAR1 table on GP100/GP104 only; GP107 leaves `0x1704` invalid).
/// Tables at [`evo_vram_base`]: instance block, PD3, PD2, PD1, PD0 (dual entries), then
/// the big-page tables packed 256 bytes apart (PDE big address is `addr >> 8`).
unsafe fn setup_pascal_bar1(
    pci: *mut c_void,
    rt: &mut EvoRuntimeState,
    bar1_attempted: &mut bool,
    bar1_identity_bytes: &mut u64,
    chip: ChipId,
    vram_bytes: u64,
    bar1_size: u64,
) {
    use nv_rs_core::gpu::legacy_hal::mmu_v2_pascal as v2;
    use nv_rs_core::gpu::legacy_hal::MmioOp;
    use nv_rs_core::mmu::ramin;
    // SAFETY: `pci` is a live BAR0 token held by the caller under `nv_rs_rm_api_lock`; the PRAMIN
    // and BAR1 writes target the VRAM tables this function allocates at the top of VRAM.
    unsafe {
        let cur = rd32(pci, REG_PBUS_BAR1_BLOCK);
        if cur == u32::MAX || cur >> 20 == 0xbad || cur & 0x8000_0000 != 0 {
            return;
        }
        *bar1_attempted = true;
        *bar1_identity_bytes = 0;
        let mapped = bar1_size.min(MAX_BAR1_IDENTITY_BYTES) & !0x1f_ffff;
        if vram_bytes < 0x2000_0000 || mapped < 0x0200_0000 {
            return;
        }
        let base = evo_vram_base(chip, vram_bytes) + EVO_BAR1_TABLES_OFFSET;
        let inst = base;
        let pd3 = base + 0x1000;
        let pd2 = base + 0x2000;
        let pd1 = base + 0x3000;
        let pd0 = base + 0x4000;
        let pts = base + 0x5000;
        let pdes = (mapped >> 21) as u32;
        if pramin_zero_vram(pci, base, 0x5000 + u64::from(pdes) * 0x100).is_err() {
            return;
        }
        let single = |addr: u64| {
            v2::encode_pde_single(v2::PdeSingleParams {
                aperture: v2::Aperture::VideoMemory,
                volatile: false,
                addr,
            })
        };
        let w64 = |a: u64, v: u64| pramin_write_words(pci, a, &[v as u32, (v >> 32) as u32]);
        if w64(pd3, single(pd2)).is_err() || w64(pd2, single(pd1)).is_err() || w64(pd1, single(pd0)).is_err() {
            return;
        }
        let mut i = 0u32;
        while i < pdes {
            let pt = pts + u64::from(i) * 0x100;
            let dual = v2::encode_pde_multi(v2::PdeMultiParams {
                aperture_big: v2::Aperture::VideoMemory,
                vol_big: false,
                addr_big: pt,
                aperture_small: v2::Aperture::Invalid,
                vol_small: false,
                addr_small: 0,
            });
            let mut e = 0u64;
            while e < 32 {
                // GP10x PTE (dev_mmu VER2_PTE): VALID bit 0, APERTURE 2:1 with VIDEO_MEMORY = 0
                // (unlike PDEs, where 1 = video), ATOMIC_DISABLE bit 7, ADDRESS_VID 32:8 (>> 12).
                let pa = (u64::from(i) << 21) + (e << 16);
                let pte = 1u64 | (1 << 7) | ((pa >> 12) << 8);
                if w64(pt + e * 8, pte).is_err() {
                    return;
                }
                e += 1;
            }
            if pramin_write_words(
                    pci,
                    pd0 + u64::from(i) * 16,
                    &[dual[0] as u32, (dual[0] >> 32) as u32, dual[1] as u32, (dual[1] >> 32) as u32],
                )
                .is_err()
            {
                return;
            }
            i += 1;
        }
        let Ok(pdb) = ramin::encode_pdb(
            Some(ramin::RootDescriptor {
                dma_address: pd3,
                aperture: ramin::Aperture::Video,
                volatile: false,
            }),
            ramin::Target::Base,
            false,
            ramin::BaseFeatures {
                version2: true,
                big_page_64k: true,
            },
        ) else {
            return;
        };
        let limit = mapped - 1;
        if pramin_write_words(pci, inst + u64::from(pdb.low.offset), &[pdb.low.value]).is_err()
            || pramin_write_words(pci, inst + u64::from(pdb.high.offset), &[pdb.high.value]).is_err()
            || pramin_write_words(pci, inst + 0x208, &[limit as u32, (limit >> 32) as u32]).is_err()
        {
            return;
        }
        wr32(pci, 0x7_0000, 1);
        wr32(pci, REG_PBUS_BAR1_BLOCK, 0x8000_0000 | (inst >> 12) as u32);
        let mut ok = false;
        let mut t = 0;
        while t < 1000 {
            if rd32(pci, REG_PBUS_BIND_STATUS) & 3 == 0 {
                ok = true;
                break;
            }
            delay_us(10);
            t += 1;
        }
        rt.bar1_bound = true;
        rt.bar1_inst_phys = inst;
        rt.bar1_pdb_phys = pd3;
        if !ok {
            return;
        }
        // HUB-only TLB invalidate of this PDB, then a bus flush (runtime invalidate_pascal_bar1).
        let ops = v2::encode_tlb_invalidate_mmio(v2::TlbInvalidateParams {
            pdb_phys: pd3,
            pdb_is_sysmem: false,
            all_va: true,
            all_pdb: false,
            replay_mode: 0,
            sys_membar: true,
            ack_type: 1,
            cache_level: 0,
        });
        // Unflushed translations stay unconfirmed: a timed-out poll leaves the identity unpublished.
        if !poll_bits(pci, v2::NV_PFB_PRI_MMU_CTRL, v2::MMU_CTRL_PRI_FIFO_SPACE, true) {
            return;
        }
        for op in &ops[..3] {
            let MmioOp::Write32 { reg, mut val } = *op else {
                return;
            };
            if reg == v2::NV_PFB_PRI_MMU_INVALIDATE {
                val |= 1 << 2;
            }
            wr32(pci, reg, val);
        }
        if !poll_bits(pci, v2::NV_PFB_PRI_MMU_CTRL, v2::MMU_CTRL_PRI_FIFO_EMPTY, true) {
            return;
        }
        wr32(pci, 0x7_0000, 1);
        if !poll_bits(pci, 0x7_0000, 3, false) {
            return;
        }
        *bar1_identity_bytes = mapped;
    }
}

#[inline(never)]
/// Takes the display over from the VBIOS/UEFI GOP before any channel is touched (nouveau
/// `gf119_disp_init` "steal display away from vbios" / `gv100_disp_init` "claim ownership"):
/// acknowledge `0x6100ac` bit 8, then clear `0x6194e8` bit 0 and wait up to 2 s for bit 1 (the
/// firmware still owning the display) to drop. On a GPU the firmware never lit, bit 1 is clear
/// and this only writes the 0 that the Pascal software-capability init writes anyway.
/// Returns false when the firmware has not released the display after the wait: the caller then
/// leaves every channel alone.
unsafe fn claim_display_from_firmware(pci: *mut c_void) -> bool {
    unsafe {
        if (rd32(pci, REG_PDISP_DSI_RM_INTR_SV) & 0x100) != 0 {
            wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x100);
        }
        // A failed or all-ones read is not a release: leave the display to the firmware.
        let own = match rd32_checked(pci, 0x6194e8) {
            Ok(v) if v != u32::MAX => v,
            _ => return false,
        };
        if (own & 3) == 0 {
            return true;
        }
        wr32(pci, 0x6194e8, own & !1);
        let mut tries = 0u32;
        // Only a valid readback with bit 1 clear ends the wait early; a failed read keeps polling.
        while tries < 20_000
            && !rd32_checked(pci, 0x6194e8).is_ok_and(|v| v != u32::MAX && (v & 2) == 0)
        {
            delay_us(100);
            tries += 1;
        }
        let after = rd32_checked(pci, 0x6194e8).unwrap_or(u32::MAX);
        // 0x4556_0007: ownership register before, after (all ones: the read failed).
        display_note(pci, 0x4556_0007, own);
        display_note(pci, 0x4556_0007, after);
        after != u32::MAX && (after & 2) == 0
    }
}

unsafe fn init_evo_pdisp(pci: *mut c_void, rt: &mut EvoRuntimeState, chip: ChipId, vram_bytes: u64) {
    unsafe {
        if vram_bytes < 0x2000_0000 {
            return;
        }
        if !claim_display_from_firmware(pci) {
            // The firmware still owns the display (0x6194e8 bit 1 set after the wait, see the
            // 0x4556_0007 notes): touch none of its channels. `instmem_phys` stays 0, so this GPU's
            // EVO slot never becomes active and display allocations fail cleanly.
            return;
        }
        // Set at every init of this GPU: a cold Core ends a takeover an earlier init recorded.
        rt.set_gop_takeover(if rt.pascal { pascal_gop_takeover(pci) } else { None });
        let gop_takeover = rt.gop_core_in_place;
        // Quiesce any leftover Base, Cursor, and Core channels to DEALLOC (0); a GOP-armed Core
        // is left as it is and connected in place (see `pascal_gop_takeover`).
        let mut h = 0u32;
        while h < 4 {
            let base = REG_PDISP_CHNCTL_BASE0 + h * 0x10;
            quiesce_channel(pci, base, 1 + h, false, true, gop_takeover);
            let curs = REG_PDISP_CHNCTL_CURS0 + h * 0x10;
            quiesce_channel(pci, curs, 0x11 + h, false, false, gop_takeover);
            h += 1;
        }
        if !gop_takeover {
            quiesce_channel(pci, REG_PDISP_CHNCTL_CORE, 0, true, true, false);
        }
        let core_after = rd32(pci, REG_PDISP_CHNCTL_CORE);
        if !gop_takeover && ((core_after >> 16) & 0x1f) != 0 {
            // Core remained wedged (e.g., from a prior aborted modeset): preserve VBIOS SOR0
            // sequencer microcode & VPLL/SOR pad config, pulse NV_PMC_ENABLE.PDISP (bit 30),
            // and restore the preserved sequencer/pad registers.
            let saved_vpll_cfg2 = rd32(pci, 0x61414c);
            let saved_seq_ctl = rd32(pci, 0x61c030);
            let saved_pll0 = rd32(pci, REG_PDISP_SOR0_PLL0);
            let saved_pll1 = rd32(pci, REG_PDISP_SOR0_PLL1);
            let saved_pll2 = rd32(pci, REG_PDISP_SOR0_PLL2);
            let saved_pll3 = rd32(pci, REG_PDISP_SOR0_PLL3);
            let saved_lane_seq = rd32(pci, REG_PDISP_SOR0_LANE_SEQ_CTL);
            let mut seq_inst = [0u32; 16];
            let mut k = 0usize;
            while k < 16 {
                seq_inst[k] = rd32(pci, 0x61c040 + (k as u32) * 4);
                k += 1;
            }
            let pmc = rd32(pci, 0x200);
            wr32(pci, 0x200, pmc & !0x4000_0000);
            let _ = rd32(pci, 0x200);
            delay_us(100);
            wr32(pci, 0x200, pmc | 0x4000_0000);
            let _ = rd32(pci, 0x200);
            delay_us(500);
            k = 0;
            while k < 16 {
                wr32(pci, 0x61c040 + (k as u32) * 4, seq_inst[k]);
                k += 1;
            }
            wr32(pci, 0x61c030, saved_seq_ctl & !0x8000_0000);
            wr32(pci, 0x61414c, saved_vpll_cfg2);
            wr32(pci, REG_PDISP_SOR0_PLL0, saved_pll0);
            wr32(pci, REG_PDISP_SOR0_PLL1, saved_pll1);
            wr32(pci, REG_PDISP_SOR0_PLL2, saved_pll2);
            wr32(pci, REG_PDISP_SOR0_PLL3, saved_pll3);
            wr32(pci, REG_PDISP_SOR0_LANE_SEQ_CTL, saved_lane_seq & !0x8000_0000);
        }
        if !channels_deallocated(pci, !gop_takeover) {
            // A channel that still runs reads its context DMAs from the instance memory replaced below. As
            // above, `instmem_phys` stays 0 and the slot stays inactive; the next init tries again.
            return;
        }

        // Program EVO class register `NV_PDISP_CLASS` (`0x61000c`, `_nv024775rm`) from
        // `NV_PDISP_CLASSES(0)` (`0x610000`, e.g. `0x9570` on GM200) and clear VBIOS bit
        // `0x610488[0]` (`_nv022694rm`) so freshly reset PDISP channels initialize cleanly.
        let class_id = rd32(pci, 0x610000) & 0xffff;
        if class_id != 0 {
            let cur_cls = rd32(pci, 0x61000c);
            if (cur_cls & 0xffff) != class_id || (cur_cls & 0x0100_0000) != 0 {
                let mut tries = 0u32;
                while tries < 1000 {
                    if (rd32(pci, 0x61000c) & 0x8000_0000) != 0 {
                        break;
                    }
                    delay_us(10);
                    tries += 1;
                }
                wr32(
                    pci,
                    0x61000c,
                    (cur_cls & 0xbeff_0000) | class_id | 0x4000_0000,
                );
                tries = 0;
                while tries < 1000 {
                    if (rd32(pci, 0x61000c) & 0x4000_0000) == 0 {
                        break;
                    }
                    delay_us(10);
                    tries += 1;
                }
            }
        }
        let mut vbios_ctl = rd32(pci, 0x610488);
        if (vbios_ctl & 1) != 0 {
            let mut tries = 0u32;
            while (vbios_ctl & 1) != 0 && tries < 1000 {
                wr32(pci, 0x610488, vbios_ctl & !1);
                delay_us(10);
                vbios_ctl = rd32(pci, 0x610488);
                tries += 1;
            }
        }

        // Populate EVO DSI software capability registers (`0x6101a0` SYS_CAP: bits `[3:0]` heads,
        // bits `[11:8]` SORs; `0x6101b4..bc` HEAD_CAP from HW `0x616104..0c`; and `0x6301c4`
        // SOR_CAP per `_nv035466rm` / `_nv057085rm`) if cleared (e.g., after a PDISP reset).
        if rt.pascal && !init_pascal_sw_caps(pci, gop_takeover) {
            return;
        }
        let cur_sys_cap = rd32(pci, 0x6101a0);
        if !rt.pascal
            && ((cur_sys_cap & 0x0000_0101) != 0x0000_0101 || rd32(pci, 0x6301c4) == 0)
        {
            let sys_cap = cur_sys_cap | 0x0000_0f0f;
            let mut h = 0u32;
            while h < 4 {
                let hb = h * 0x800;
                let mut r = 0u32;
                while r < 3 {
                    let hw_cap = rd32(pci, 0x616104 + hb + r * 4);
                    let sw_cap = if hw_cap != 0 {
                        ((hw_cap & 0x7fff) << 16) | ((hw_cap >> 16) & 0x7fff)
                    } else {
                        0x1000_1000
                    };
                    wr32(pci, 0x6101b4 + hb + r * 4, sw_cap);
                    r += 1;
                }
                h += 1;
            }
            let mut s = 0u32;
            while s < 4 {
                let sor_cap_reg = 0x6301c4 + s * 0x800;
                let cur_sc = rd32(pci, sor_cap_reg);
                wr32(pci, sor_cap_reg, cur_sc | 0x0300_2b00);
                s += 1;
            }
            wr32(pci, 0x6101a0, sys_cap);
        }

        let instmem_phys = evo_vram_base(chip, vram_bytes);
        if pramin_zero_vram(pci, instmem_phys, EVO_INSTMEM_BYTES).is_err() {
            return;
        }

        let inst_val = evo_inst_mem0_reg(instmem_phys, EvoAperture::VidMem);
        if wr32_checked(pci, REG_PDISP_DSI_INST_MEM0, inst_val).is_err() {
            return;
        }
        let Ok(inst_readback) = rd32_checked(pci, REG_PDISP_DSI_INST_MEM0) else {
            return;
        };
        if inst_readback == u32::MAX || inst_readback != inst_val {
            return;
        }

        if rt.pascal {
            display_note(pci, 0x4556_0002, inst_val);
        }
        // Clear any pending awaken/exception/supervisor interrupts and enable SV1/SV2/SV3 + awaken.
        if wr32_checked(pci, 0x61008c, 0x0001_ffff).is_err()
            || wr32_checked(pci, 0x61009c, 0x0001_ffff).is_err()
            || wr32_checked(pci, REG_PDISP_DSI_RM_INTR_SV, 0x0000_0307).is_err()
            || wr32_checked(pci, REG_PDISP_DSI_RM_INTR_EN0_SV, 0x0000_0307).is_err()
            || wr32_checked(pci, REG_PDISP_DSI_RM_INTR_EN0_AWAKEN, 0x0001_ffff).is_err()
        {
            return;
        }

        rt.instmem_phys = instmem_phys;
    }
}

#[inline(always)]
fn family_from_boot0(boot0: u32) -> ArchFamily {
    match (boot0 >> 20) & 0x1ff {
        0x110..=0x11f => ArchFamily::Maxwell1,
        0x120..=0x12f => ArchFamily::Maxwell2,
        0x130..=0x13f => ArchFamily::Pascal,
        0x140..=0x14f => ArchFamily::Volta,
        _ => ArchFamily::Maxwell2,
    }
}

/// Unbinds Maxwell BAR1 block (`0x1704`) and verifies `NV_PBUS_BIND_STATUS[1:0] == 0`.
#[inline(never)]
unsafe fn unbind_maxwell_bar1_checked(pci: *mut c_void) -> bool {
    unsafe {
        let Ok(cur) = rd32_checked(pci, REG_PBUS_BAR1_BLOCK) else {
            return false;
        };
        if cur == u32::MAX {
            return false;
        }
        if wr32_checked(pci, REG_PBUS_BAR1_BLOCK, bar1_block_unbind(cur)).is_err() {
            return false;
        }
        let mut tries = 0u32;
        while tries < 1000 {
            let Ok(st) = rd32_checked(pci, REG_PBUS_BIND_STATUS) else {
                return false;
            };
            if st != u32::MAX && (st & 3) == 0 {
                return true;
            }
            delay_us(10);
            tries += 1;
        }
        false
    }
}

#[inline(never)]
unsafe fn clear_evo_disp_objects(gpu_id: u32) {
    unsafe {
        let objs = ptr::addr_of_mut!(EVO_DISP_OBJS) as *mut EvoDispObj;
        let mut o = 0usize;
        while o < MAX_EVO_DISP_OBJS {
            if (*objs.add(o)).in_use && (*objs.add(o)).gpu_id == gpu_id {
                *objs.add(o) = EvoDispObj::empty();
            }
            o += 1;
        }
    }
}

/// Whether the Base and Cursor channels, and the Core with `with_core`, all read back `DEALLOC`. Only the
/// status field counts for a Cursor: GP10x keeps CHNCTL bit 7 set (`quiesce_channel`).
#[inline(never)]
unsafe fn channels_deallocated(pci: *mut c_void, with_core: bool) -> bool {
    unsafe {
        let idle = |reg: u32, busy: u32| {
            rd32_checked(pci, reg).is_ok_and(|v| v != u32::MAX && (v & busy) == 0)
        };
        let mut h = 0u32;
        while h < 4 {
            if !idle(REG_PDISP_CHNCTL_BASE0 + h * 0x10, 0x001f_0000)
                || !idle(REG_PDISP_CHNCTL_CURS0 + h * 0x10, 0x0003_0000)
            {
                return false;
            }
            h += 1;
        }
        !with_core || idle(REG_PDISP_CHNCTL_CORE, 0x001f_0000)
    }
}

/// `gop_takeover`: the GPU's own takeover state (`quiesce_channel`).
#[inline(never)]
unsafe fn quiesce_all_evo_channels(pci: *mut c_void, gop_takeover: bool) -> bool {
    unsafe {
        let mut all_quiesced = true;
        let mut h = 0u32;
        while h < 4 {
            let base = REG_PDISP_CHNCTL_BASE0 + h * 0x10;
            if !quiesce_channel(pci, base, 1 + h, false, true, gop_takeover) {
                all_quiesced = false;
            }
            let curs = REG_PDISP_CHNCTL_CURS0 + h * 0x10;
            if !quiesce_channel(pci, curs, 0x11 + h, false, false, gop_takeover) {
                all_quiesced = false;
            }
            h += 1;
        }
        if !quiesce_channel(pci, REG_PDISP_CHNCTL_CORE, 0, true, true, gop_takeover) {
            all_quiesced = false;
        }
        all_quiesced
    }
}

#[inline(never)]
unsafe fn unregister_slot(slot: &mut EvoGpuSlot, gpu_id: u32) {
    unsafe {
        let pci = slot.pci;
        let needs_channel_quiesce =
            slot.rt.active || slot.rt.has_any_channel() || slot.quiesce_pending;
        let needs_hw_quiesce = needs_channel_quiesce || slot.rt.bar1_bound;
        if pci.is_null() && (slot.quiesce_pending || slot.rt.bar1_bound) {
            // An earlier call released the removed device's lease with the stop unconfirmed, and a
            // GPU's removal comes here twice. Only `configure_pre_gsp_display` has a device to
            // confirm the stop with, when the GPU is probed again.
            return;
        }
        let mut all_quiesced = true;
        if needs_hw_quiesce && !pci.is_null() {
            if nv_rs_pci_is_removed(pci) {
                if needs_channel_quiesce {
                    slot.quiesce_pending = true;
                }
                all_quiesced = false;
            } else {
                if needs_channel_quiesce {
                    if quiesce_all_evo_channels(pci, slot.rt.gop_core_in_place) {
                        slot.quiesce_pending = false;
                    } else {
                        slot.quiesce_pending = true;
                        all_quiesced = false;
                    }
                }
                if all_quiesced && slot.rt.bar1_bound {
                    slot.bar1_identity_bytes = 0;
                    if !unbind_maxwell_bar1_checked(pci) {
                        all_quiesced = false;
                    }
                }
            }
            if all_quiesced {
                slot.quiesce_pending = false;
                slot.rt.reset();
            } else {
                // Keep unconfirmed channel / BAR1 ownership quarantined so teardown can retry
                // without releasing hardware state. Once PCI removal marks the adapter removed,
                // release the dead PCI lease so BAR0 is freed before the next probe while
                // keeping channel/BAR1 quarantine attached to `owner_gpu_id`.
                slot.rt.active = false;
                if nv_rs_pci_is_removed(pci) {
                    slot.pci = ptr::null_mut();
                    nv_rs_pci_put(pci);
                }
                return;
            }
        }
        clear_evo_disp_objects(gpu_id);
        if slot.topo.initialized && slot.topo.gpu_id == gpu_id {
            slot.topo.reset();
        }
        slot.rt.reset();
        slot.owner_gpu_id = None;
        slot.bar1_attempted = false;
        slot.bar1_identity_bytes = 0;
        slot.quiesce_pending = false;
        slot.pci = ptr::null_mut();
        if !pci.is_null() {
            nv_rs_pci_put(pci);
        }
    }
}

/// Retries teardown of any retained EVO PCI lease for `gpu_id` during PCI removal DMA
/// retirement (`nv_rs_gpu_pm_retry_dma_leases`). Returns `true` when no PCI lease remains held.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
#[inline(never)]
pub(crate) unsafe fn retry_retained_pci_lease(gpu_id: u32) -> bool {
    unsafe {
        let Some(slot) = slot_for_gpu_mut(gpu_id) else {
            return true;
        };
        if slot.rt.active || slot.pci.is_null() {
            return true;
        }
        unregister_slot(slot, gpu_id);
        slot.pci.is_null()
    }
}

/// Whether the EVO runtime drives the display of a GPU with `PMC_BOOT_0` architecture `arch`.
/// GP100 (`0x130`) and GV100 (`0x140`) have none here: a slot for them would take their display
/// allocations away from the local display allocator and then refuse them.
///
/// On Maxwell the EVO setup binds BAR1 to its own identity map, the only way for the CPU to reach a
/// framebuffer there. Where the legacy runtime has bound BAR1 already (`userd_bar1`, the channels'
/// USERD pool of a GM107), that would take the doorbells of every channel away, so such a GPU stays
/// without EVO until both can share one BAR1 address space. Pascal leaves a bound BAR1 alone.
const fn has_evo_runtime(arch: u32, userd_bar1: bool) -> bool {
    match arch {
        0x110..=0x12f => !userd_bar1,
        0x132..=0x13f => true,
        _ => false,
    }
}

/// Initializes pre-GSP VBIOS DCB 4.x display topology, Maxwell BAR1 identity mapping, and EVO
/// v02_05 Display Instance Memory when display hardware is not fused off. `userd_bar1`: the legacy
/// runtime has bound BAR1 to its USERD pool.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`, and `pci` is a live mapped PCI device token for `gpu_id`.
#[inline(never)]
pub(crate) unsafe fn configure_pre_gsp_display(
    gpu_id: u32,
    pci: *mut c_void,
    boot0: u32,
    opt_display_fuse: u32,
    vram_bytes: u64,
    bar1_size: u64,
    userd_bar1: bool,
) {
    unsafe {
        if pci.is_null() || (opt_display_fuse & 1) != 0 {
            return;
        }
        let arch = (boot0 >> 20) & 0x1ff;
        if !has_evo_runtime(arch, userd_bar1) {
            return;
        }
        let family = family_from_boot0(boot0);
        let boot42_arch = (arch & 0x1f0) >> 4;
        let boot42_impl = arch & 0xf;
        let prof = DisplayProfile::for_chip(family, boot42_arch, boot42_impl);
        let Some(chip) = nv_rs_core::gpu::legacy_hal::chip::profile_for_pmc_boot(boot0, 0).map(|p| p.id)
        else {
            return;
        };
        let Some(slot) = alloc_slot_for_gpu_mut(gpu_id) else {
            return;
        };
        // If this slot holds retained teardown state from an earlier bind, retire any
        // removed old PCI lease without issuing MMIO through it, and quiesce channels
        // through the live PCI token before reconfiguring. Use `unregister_slot(slot, ...)`
        // so we never create an aliasing `&mut EvoGpuSlot`.
        if slot.owner_gpu_id == Some(gpu_id) {
            let old_pci = slot.pci;
            if !old_pci.is_null() && old_pci != pci {
                if nv_rs_pci_is_removed(old_pci) {
                    slot.pci = ptr::null_mut();
                    nv_rs_pci_put(old_pci);
                } else {
                    unregister_slot(slot, gpu_id);
                    if slot.owner_gpu_id.is_some() {
                        return;
                    }
                }
            } else if !old_pci.is_null()
                && !slot.rt.active
                && (slot.rt.has_any_channel() || slot.quiesce_pending || slot.rt.bar1_bound)
            {
                unregister_slot(slot, gpu_id);
                if slot.owner_gpu_id.is_some() {
                    return;
                }
            }
            if slot.owner_gpu_id == Some(gpu_id) && slot.pci.is_null() {
                let mut ok_quiesce = true;
                if slot.rt.has_any_channel() || slot.quiesce_pending {
                    if quiesce_all_evo_channels(pci, slot.rt.gop_core_in_place) {
                        slot.quiesce_pending = false;
                    } else {
                        slot.quiesce_pending = true;
                        ok_quiesce = false;
                    }
                }
                if ok_quiesce && slot.rt.bar1_bound {
                    slot.bar1_identity_bytes = 0;
                    if !unbind_maxwell_bar1_checked(pci) {
                        ok_quiesce = false;
                    }
                }
                if !ok_quiesce {
                    return;
                }
                clear_evo_disp_objects(gpu_id);
                slot.topo.reset();
                slot.rt.reset();
                slot.owner_gpu_id = None;
                slot.bar1_attempted = false;
                slot.bar1_identity_bytes = 0;
                slot.quiesce_pending = false;
            }
        }
        // Reuse the existing owned PCI lease on same-token resume rather than leaking a
        // second reference count increment on `pci`.
        if slot.pci != pci {
            if !nv_rs_pci_get(pci) {
                return;
            }
            slot.pci = pci;
        }
        slot.topo.reset();
        slot.rt.reset();
        slot.owner_gpu_id = Some(gpu_id);
        slot.bar1_attempted = false;
        slot.bar1_identity_bytes = 0;
        // A failed PCI read is not an end-of-list: it fails the topology parse instead.
        let ok = read_prom_dcb_board_info_checked_into(&mut slot.topo.board, |addr| {
            let mut val = 0u32;
            // The reader passes ROM-relative offsets; BAR0 reads need the PROM base added.
            let bar0 = u64::from(nv_rs_core::gpu::rom::PROM_BASE) + u64::from(addr);
            if nv_rs_pci_read32(pci, bar0, &mut val) == 0 {
                Ok(val)
            } else {
                Err(())
            }
        });
        if ok {
            slot.topo.finalize_init(gpu_id, family, u32::from(prof.max_heads));
            // Maxwell1/Maxwell2 (0x110..=0x12f) use GMMU V1 BAR1 + EVO v02_04/v02_05 PDISP.
            if (0x132..=0x13f).contains(&arch) {
                // Pascal GP102..GP108 (EVO v02_08, 0x9870/NV987D). The legacy runtime owns BAR1
                // (USERD span), so do not install the Maxwell identity BAR1; the Core pushbuffer
                // is coherent sysmem and scanout needs no CPU mapping.
                slot.rt.pascal = true;
                setup_pascal_bar1(
                    pci,
                    &mut slot.rt,
                    &mut slot.bar1_attempted,
                    &mut slot.bar1_identity_bytes,
                    chip,
                    vram_bytes,
                    bar1_size,
                );
                display_note(pci, 0x4556_0005, (slot.bar1_identity_bytes >> 20) as u32);
                init_evo_pdisp(pci, &mut slot.rt, chip, vram_bytes);
                let gop_dpys = pascal_gop_dp_outputs(&slot.rt, &slot.topo);
                slot.topo.gop_dp_mask = gop_dpys;
                slot.topo.gop_sor_mask = slot.rt.gop_takeover().map_or(0, |g| g.sors);
                slot.rt.gop.dpys = gop_dpys;
                if slot.rt.instmem_phys != 0 {
                    slot.rt.active = true;
                    slot.rt.gpu_id = gpu_id;
                }
                display_note(pci, 0x4556_0001, slot.rt.instmem_phys as u32 | u32::from(slot.rt.active));
            } else if (0x110..=0x12f).contains(&arch) {
                setup_maxwell_bar1(
                    pci,
                    &mut slot.rt,
                    &mut slot.bar1_attempted,
                    &mut slot.bar1_identity_bytes,
                    chip,
                    vram_bytes,
                    bar1_size,
                );
                if slot.bar1_identity_bytes != 0 || !slot.rt.bar1_bound {
                    init_evo_pdisp(pci, &mut slot.rt, chip, vram_bytes);
                }
                if slot.rt.instmem_phys != 0 {
                    slot.rt.active = true;
                    slot.rt.gpu_id = gpu_id;
                } else if slot.rt.bar1_bound {
                    // Stop advertising BAR1 before starting unbind; if unbind cannot be
                    // confirmed, retain `bar1_bound` and `owner_gpu_id` for unregister retry.
                    slot.bar1_identity_bytes = 0;
                    if unbind_maxwell_bar1_checked(pci) {
                        slot.rt.bar1_bound = false;
                        slot.rt.bar1_inst_phys = 0;
                        slot.rt.bar1_pdb_phys = 0;
                    }
                }
            }
        }
        // Only keep the slot + PCI lease if topology, active EVO runtime, or unconfirmed
        // BAR1 teardown remains owned by `gpu_id`.
        if !(slot.topo.initialized || slot.rt.active || slot.rt.bar1_bound) {
            slot.topo.reset();
            slot.rt.reset();
            slot.owner_gpu_id = None;
            slot.bar1_attempted = false;
            slot.bar1_identity_bytes = 0;
            slot.pci = ptr::null_mut();
            nv_rs_pci_put(pci);
        }
    }
}

/// Clears pre-GSP display state and tears down EVO channels & BAR1 binding on unload.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
#[inline(never)]
pub(crate) unsafe fn unregister_pre_gsp_display(gpu_id: u32) {
    unsafe {
        let Some(slot) = slot_for_gpu_mut(gpu_id) else {
            clear_evo_disp_objects(gpu_id);
            return;
        };
        unregister_slot(slot, gpu_id);
    }
}

/// Returns `Some(mapped_bytes)` when EVO runtime attempted Maxwell BAR1 binding for `gpu_id`
/// (`Some(0)` if BAR1 bind/invalidate failed), or `None` for non-EVO GPUs.
#[inline]
pub(crate) unsafe fn bar1_identity_window(gpu_id: u32) -> Option<u64> {
    unsafe {
        let slot = slot_for_gpu_mut(gpu_id)?;
        if slot.bar1_attempted {
            Some(if slot.rt.bar1_bound {
                slot.bar1_identity_bytes
            } else {
                0
            })
        } else {
            None
        }
    }
}

/// Returns true if `gpu_id` has an active EVO pre-GSP topology or hardware runtime slot.
#[inline]
pub(crate) unsafe fn has_gpu(gpu_id: u32) -> bool {
    unsafe {
        slot_for_gpu_mut(gpu_id)
            .is_some_and(|s| (s.topo.initialized || s.rt.active) && !s.pci.is_null())
    }
}

/// Records ownership of an EVO display RM object (`DispCommon`, `Disp`, or display channel)
/// so subsequent `Control`/`Alloc`/`Free` ops resolve the exact target `gpu_id`.
#[inline(never)]
pub(crate) unsafe fn register_disp_object(h_client: u32, h_object: u32, gpu_id: u32) {
    unsafe {
        let objs = ptr::addr_of_mut!(EVO_DISP_OBJS) as *mut EvoDispObj;
        let mut free_idx = None;
        let mut i = 0usize;
        while i < MAX_EVO_DISP_OBJS {
            let e = &mut *objs.add(i);
            if e.in_use && e.h_client == h_client && e.h_object == h_object {
                e.gpu_id = gpu_id;
                return;
            }
            if !e.in_use && free_idx.is_none() {
                free_idx = Some(i);
            }
            i += 1;
        }
        if let Some(idx) = free_idx {
            *objs.add(idx) = EvoDispObj {
                in_use: true,
                h_client,
                h_object,
                gpu_id,
            };
        }
    }
}

/// Resolves the `gpu_id` owning `(h_client, h_object)` in the EVO display object table.
#[inline(never)]
pub(crate) unsafe fn gpu_for_disp_object(h_client: u32, h_object: u32) -> Option<u32> {
    unsafe {
        let objs = ptr::addr_of!(EVO_DISP_OBJS) as *const EvoDispObj;
        let mut i = 0usize;
        while i < MAX_EVO_DISP_OBJS {
            let e = &*objs.add(i);
            if e.in_use && e.h_client == h_client && e.h_object == h_object {
                return Some(e.gpu_id);
            }
            i += 1;
        }
        None
    }
}

/// Removes a single `(h_client, h_object)` record from `EVO_DISP_OBJS`, returning true if present.
#[inline(never)]
pub(crate) unsafe fn unregister_disp_object(h_client: u32, h_object: u32) -> bool {
    unsafe {
        let objs = ptr::addr_of_mut!(EVO_DISP_OBJS) as *mut EvoDispObj;
        let mut removed = false;
        let mut i = 0usize;
        while i < MAX_EVO_DISP_OBJS {
            let e = &mut *objs.add(i);
            if e.in_use && e.h_client == h_client && e.h_object == h_object {
                *e = EvoDispObj::empty();
                removed = true;
            }
            i += 1;
        }
        removed
    }
}

/// Registers a VRAM (`0x0040`/`0`) or DMA-coherent sysmem (`0x003e`) surface in EVO runtime.
#[inline(never)]
pub(crate) unsafe fn register_mem(
    gpu_id: u32,
    h_client: u32,
    h_memory: u32,
    h_class: u32,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
) -> Option<u32> {
    unsafe {
        let slot = slot_for_gpu_mut(gpu_id)?;
        if !slot.rt.active || slot.pci.is_null() {
            return None;
        }
        let target = if h_class == 0x003e {
            EvoAperture::SysCoh
        } else {
            EvoAperture::VidMem
        };
        match slot
            .rt
            .register_mem(h_client, h_memory, phys_addr, size, target, pte_kind as u8)
        {
            Ok(()) => Some(0),
            Err(e) => Some(e),
        }
    }
}

/// Allocates an EVO ContextDMA descriptor in Display Instance Memory via PRAMIN.
#[inline(never)]
pub(crate) unsafe fn alloc_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_ctxdma: u32,
    h_memory: u32,
    offset: u64,
    limit: u64,
) -> Option<u32> {
    unsafe {
        let slot = slot_for_gpu_mut(gpu_id)?;
        if !slot.rt.active || slot.pci.is_null() {
            return None;
        }
        let pci = slot.pci;
        match slot
            .rt
            .alloc_ctxdma(h_client, h_ctxdma, h_memory, offset, limit)
        {
            Ok((ctx_slot, prev, inst_off, desc)) => {
                if let Err(e) = pramin_write_words(pci, slot.rt.instmem_phys + inst_off, &desc) {
                    slot.rt.rollback_ctxdma(ctx_slot, prev);
                    Some(e)
                } else {
                    Some(0)
                }
            }
            Err(e) => Some(e),
        }
    }
}

/// Binds an EVO ContextDMA into the Display Instance Memory 512-entry hash table via PRAMIN.
#[inline(never)]
pub(crate) unsafe fn bind_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> Option<u32> {
    unsafe {
        let slot = slot_for_gpu_mut(gpu_id)?;
        if !slot.rt.active || slot.pci.is_null() {
            return None;
        }
        let pci = slot.pci;
        match slot
            .rt
            .bind_ctxdma(h_client, h_channel, h_ctxdma, EVO_HW_CLIENT_ID)
        {
            Ok((_, hash_off, entry)) => {
                if let Err(e) = pramin_write_words(pci, slot.rt.instmem_phys + hash_off, &entry) {
                    // The entry may have been written: its bucket stays taken until a free of the
                    // ContextDMA or the channel clears it, or a new bind rewrites it.
                    Some(e)
                } else {
                    Some(0)
                }
            }
            Err(e) => Some(e),
        }
    }
}

#[inline(never)]
unsafe fn resolve_active_slot_for_channel(
    gpu_id_hint: Option<u32>,
    h_client: u32,
    h_pb_ctx: u32,
) -> Option<&'static mut EvoGpuSlot> {
    unsafe {
        if let Some(gpu_id) = gpu_id_hint {
            let s = slot_for_gpu_mut(gpu_id)?;
            return if s.rt.active && !s.pci.is_null() {
                Some(s)
            } else {
                None
            };
        }
        let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
        if h_pb_ctx != 0 {
            let mut i = 0usize;
            while i < MAX_EVO_GPUS {
                let s = &mut *base.add(i);
                if s.rt.active
                    && !s.pci.is_null()
                    && s.rt.find_ctxdma(h_client, h_pb_ctx).is_some()
                {
                    return Some(s);
                }
                i += 1;
            }
        }
        let mut active_idx = None;
        let mut i = 0usize;
        while i < MAX_EVO_GPUS {
            let s = &*base.add(i);
            if s.rt.active && !s.pci.is_null() {
                if active_idx.is_some() {
                    return None;
                }
                active_idx = Some(i);
            }
            i += 1;
        }
        active_idx.map(|idx| &mut *base.add(idx))
    }
}

/// Programs hardware `PBBASE`/`SUBDEV`/`CLIENT_ID`/`PUT`/`CHNCTL` when `Core` (`0x957d`),
/// `Base` (`0x927c`), or `CursorImm` (`0x917a`) is allocated on an active EVO GPU.
#[inline(never)]
pub(crate) unsafe fn alloc_channel(
    gpu_id_hint: Option<u32>,
    h_client: u32,
    h_channel: u32,
    ch_class: u32,
    instance: u32,
    h_pb_ctx: u32,
) -> Option<u32> {
    unsafe {
        let info = evo_channel_info(ch_class, instance)?;
        let slot = resolve_active_slot_for_channel(gpu_id_hint, h_client, h_pb_ctx)?;
        let pci = slot.pci;

        let dma_ctx = if info.is_dma {
            let Some(ctx) = slot.rt.find_ctxdma(h_client, h_pb_ctx) else {
                return Some(0x1f); // NV_ERR_INVALID_ARGUMENT
            };
            Some(ctx)
        } else {
            None
        };

        // Reserve the hardware channel slot BEFORE touching registers so a second handle
        // targeting an already-allocated `chn_num` is rejected without clobbering the owner.
        let ch_slot = match slot
            .rt
            .reserve_channel(h_client, h_channel, ch_class, instance, info)
        {
            Ok(s) => s,
            Err(e) => return Some(e),
        };

        let allocated = match rd32_checked(pci, info.chnctl_reg) {
            Ok(v) if v != u32::MAX => ((v >> 16) & 0x1f) != 0,
            _ => {
                // State unknown: program nothing. The channel was not touched, so nothing is kept.
                slot.rt.unreserve_channel(ch_slot);
                return Some(NV_ERR_GENERIC);
            }
        };
        if info.is_core && slot.rt.gop_core_in_place && !allocated {
            // The GOP's Core was freed since the display init, and its heads went off with it. Finish
            // the init the takeover left out; this Core connects like one of a cold GPU.
            if !init_pascal_sw_caps(pci, false) {
                // The takeover stays recorded, so the next Core allocation tries again.
                slot.rt.unreserve_channel(ch_slot);
                return Some(NV_ERR_GENERIC);
            }
            slot.end_gop_takeover();
        }
        // A GOP-armed Core (Pascal takeover) is connected in place, not torn down first.
        let gop_takeover = slot.rt.gop_core_in_place;
        let in_place = info.is_core && gop_takeover;
        // First disable channel cleanly using TRASH_AND_ABORT if not already DEALLOC (0).
        if !in_place && allocated {
            let (reg, chn) = (info.chnctl_reg, info.chn_num);
            if !quiesce_channel(pci, reg, chn, info.is_core, info.is_dma, gop_takeover) {
                // It may still fetch from its old push buffer: leave PBBASE alone, and keep
                // `chn_num` reserved until a free confirms DEALLOC.
                return Some(nv_rs_core::rmapi::status::TIMEOUT.0);
            }
        }

        let mut ready = false;
        if let Some(ctx) = dma_ctx {
            let stride = info.chn_num * 0x10;
            // GP102+ moved PBBASE/SUBDEV/CLIENT_ID to 0x611494 and dropped SUBDEV bit 31
            // (stock 580.196.07 on a Quadro P400: 0x611494 = 0x101, 0x611498 = 0x10000,
            // 0x61149c = 1 for the Core channel).
            let (pb_reg, subdev) = if slot.rt.pascal {
                (REG_PDISP_PBBASE_CORE_GP102, 0x0001_0000)
            } else {
                (REG_PDISP_PBBASE_CORE, 0x8001_0000)
            };
            debug_assert!(REG_PDISP_SUBDEV_CORE == REG_PDISP_PBBASE_CORE + 4);
            debug_assert!(REG_PDISP_CLIENT_ID_CORE == REG_PDISP_PBBASE_CORE + 8);
            wr32(pci, pb_reg + stride, evo_pbbase_reg(ctx.phys_base, ctx.target));
            wr32(pci, pb_reg + 4 + stride, subdev);
            wr32(pci, pb_reg + 8 + stride, EVO_HW_CLIENT_ID);
            // `_nv023124rm` enables PUTPTR_WRITE (0x10) before resetting PUT = 0 so hardware
            // latches the initial PUT register before ALLOC/CONN transition.
            if slot.rt.pascal && info.is_core {
                // Stock (static analysis): no Core alloc while a supervisor interrupt is latched.
                let _ = pascal_ack_disp_intr(pci);
            }
            if in_place {
                // Stock's in-place connect of the live GOP Core (static analysis): `_nv023124rm`
                // RMW `CHNCTL |= 0x10` (PUT enable; not the literal `0x10`), then
                // `_nv023116rm` `rd | 0x87` and `_nv023118rm` `rd | 0x200`. No PUT = 0 and no
                // literal `0x0100_0013` on the live Core, and stock does not poll the channel
                // state after the chain. Observed on GTX 1060 as boot display: `0x0d0500b9` ->
                // `0x2d0b00bb` -> `0x2d0b02bb`, and the Core executes the following modesets.
                // Every access is checked; a failed one leaves `ready` false, so the
                // channel goes through the normal quiesce.
                // The `0x87` step verifies ALLOC|CONN|bit 7 only: bit 2 is not kept on readback.
                ready = chnctl_or_verified(pci, info.chnctl_reg, 0x10, 0x10)
                    && chnctl_or_verified(pci, info.chnctl_reg, 0x87, 0x83)
                    && chnctl_or_verified(pci, info.chnctl_reg, 0x200, 0x200);
            } else {
                wr32(pci, info.chnctl_reg, 0x0000_0010);
                wr32(pci, REG_PDISP_USER_BASE + info.chn_num * 0x1000, 0);
                // Enable ALLOC(0x1) | CONN(0x2) | PUTPTR_WRITE(0x10) (+ FCODEINIT 0x0100_0000 on Core).
                let ctl = if info.is_core { 0x0100_0013 } else { 0x0000_0013 };
                wr32(pci, info.chnctl_reg, ctl);
            }
            let max_tries = if in_place { 0 } else { 2000 };
            let mut tries = 0u32;
            let mut events = 0u32;
            while tries < max_tries {
                let ctl = rd32(pci, info.chnctl_reg);
                let st = (ctl >> 16) & 0x1f;
                // Stock 580.178.04 `_nv022648rm` (.text+0x34bd60) writes `CHNCTL` = 0x13 for a Base
                // channel and then waits in `_nv024055rm` (+0x34e790) -> `_nv024059rm` (+0x34d9a0)
                // until bit `CHNCTL[19:16]` of a per-class mask is set; the mask for Base, at
                // .rodata+0x4c51290 [2], is 0x8: state 0x03 and no other. GP10x uses these functions
                // (table bits 7 and 8, the ones that get the 0x611494 registers of `_nv023499rm`).
                // Seen on a Quadro P400 under stock 580.196.07: CHNCTL_BASE = 0x4003009b.
                let connected = if slot.rt.pascal && !info.is_core {
                    ctl != u32::MAX && st & 0xf == 0x03
                } else {
                    (0x0a..=0x0d).contains(&st) || (!info.is_core && st == 0x05)
                };
                if connected {
                    ready = true;
                    break;
                }
                // A display the firmware left running can raise a supervisor request or a
                // channel exception while the channel connects; nothing else services them
                // here, and the channel never leaves INIT until they are handled.
                let sv = rd32(pci, REG_PDISP_DSI_RM_INTR_SV);
                if sv != u32::MAX && (sv & 0x7) != 0 {
                    wr32(pci, REG_PDISP_DSI_RM_INTR_SV, sv & 0x7);
                    resume_supervisor(pci);
                    events |= 1;
                }
                if sv != u32::MAX && (sv & 0x8000_0000) != 0 {
                    // Unnamed GP102+ event (stock enables it in 0x6100b0 once the Core runs);
                    // acknowledged like nouveau's gf119_disp_intr does with unknown bits.
                    wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x8000_0000);
                    events |= 2;
                }
                if (rd32(pci, 0x61009c) & (1u32 << info.chn_num)) != 0 {
                    if (events & 4) == 0 {
                        // 0x4556_0008: exception method/status of the connecting channel.
                        display_note(pci, 0x4556_0008, rd32(pci, channel_exception_reg(pci, info.chn_num)));
                    }
                    clear_channel_exception(pci, info.chn_num);
                    events |= 4;
                }
                delay_us(20);
                tries += 1;
            }
            if !ready || events != 0 {
                // 0x4556_0009: channel, state, events (1 supervisor, 2 GP102 bit 31,
                // 4 exception), then CHNCTL, 0x6100ac and 0x6194e8 as they are now.
                display_note(pci, 0x4556_0009, (info.chn_num << 16) | (u32::from(ready) << 8) | events);
                display_note(pci, 0x4556_0009, rd32(pci, info.chnctl_reg));
                display_note(pci, 0x4556_0009, rd32(pci, REG_PDISP_DSI_RM_INTR_SV));
                display_note(pci, 0x4556_0009, rd32(pci, 0x6194e8));
            }
        } else {
            // CursorImm PIO channel (`0x917a`): ALLOC(1) | CONN(4) = 0x5;
            // EVO v02_05 reports IDLE in bits `[17:16]` (`0x0001_0000`), legacy in bit 7 (`0x80`).
            wr32(pci, info.chnctl_reg, 0x0000_0005);
            let mut tries = 0u32;
            while tries < 1000 {
                if (rd32(pci, info.chnctl_reg) & 0x0003_0080) != 0 {
                    ready = true;
                    break;
                }
                delay_us(10);
                tries += 1;
            }
        }
        if ready && slot.rt.pascal && info.is_dma {
            // Stock per-channel exception enable after connect (0x610090 |= 1 << chn).
            wr32(pci, 0x610090, rd32(pci, 0x610090) | (1 << info.chn_num));
            if info.is_core {
                // Stock right after the Core connects (P400 trace): SV interrupt enable bit 31,
                // 0x6100d0 = 0x000f00ff, then a 16-entry indirect table at 0x610340 (data word at
                // +4 first, then 0xc000_0080 at +0): data = (i & 3) << 21 | (i >> 2) << 13 | 0xa.
                wr32(pci, 0x6100b0, rd32(pci, 0x6100b0) | 0x8000_0000);
                wr32(pci, 0x6100d0, 0x000f_00ff);
                let mut i = 0u32;
                while i < 16 {
                    wr32(pci, 0x610344 + i * 8, ((i & 3) << 21) | ((i >> 2) << 13) | 0xa);
                    wr32(pci, 0x610340 + i * 8, 0xc000_0080);
                    i += 1;
                }
            }
        }
        if !ready {
            // Release reservation only if hardware reached DEALLOC; otherwise quarantine `chn_num`.
            let (reg, chn) = (info.chnctl_reg, info.chn_num);
            if quiesce_channel(pci, reg, chn, info.is_core, info.is_dma, gop_takeover) {
                slot.rt.unreserve_channel(ch_slot);
            }
            return Some(nv_rs_core::rmapi::status::TIMEOUT.0);
        }
        Some(0)
    }
}

/// Outcome of an EVO hardware teardown (`free_object` / `free_client`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EvoFreeResult {
    pub(crate) owned: bool,
    pub(crate) failed: bool,
}

/// Cleans up EVO hardware channel / hash slots on RM `Free`.
/// Retains channel ownership (quarantining `chn_num`) and reports `failed = true` if hardware
/// fails to reach `DEALLOC`, and leaves any hash bucket whose PRAMIN clear fails occupied.
#[inline(never)]
pub(crate) unsafe fn free_object(h_client: u32, h_object: u32) -> EvoFreeResult {
    unsafe {
        let mut owned = gpu_for_disp_object(h_client, h_object).is_some();
        let mut failed = false;
        let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
        let zero = [0u32; 2];
        let mut s_idx = 0usize;
        while s_idx < MAX_EVO_GPUS {
            let slot = &mut *base.add(s_idx);
            if slot.quarantines(h_client, Some(h_object)) {
                owned = true;
                failed = true;
            } else if slot.rt.active && !slot.pci.is_null() {
                let pci = slot.pci;
                // Quiesce any matching hardware channel BEFORE clearing hash entries or
                // releasing software ownership.
                let mut ch_quiesce_failed = false;
                let mut matched_chn_mask = 0u64;
                let mut i = 0usize;
                while i < slot.rt.channels.len() {
                    let ch = slot.rt.channels[i];
                    if ch.in_use && ch.h_client == h_client && ch.h_channel == h_object {
                        owned = true;
                        if ch.chn_num < 64 {
                            matched_chn_mask |= 1u64 << ch.chn_num;
                        }
                        let gop = slot.rt.gop_core_in_place;
                        let is_core = ch.chn_num == 0;
                        if !quiesce_channel(pci, ch.chnctl_reg, ch.chn_num, is_core, ch.is_dma, gop) {
                            ch_quiesce_failed = true;
                            failed = true;
                        }
                    }
                    i += 1;
                }
                if ch_quiesce_failed {
                    s_idx += 1;
                    continue;
                }
                // Clear all matching hash buckets in PRAMIN BEFORE releasing ContextDMA
                // descriptor slots or channel reservations, so a failed PRAMIN clear keeps
                // descriptors and channel numbers quarantined against reuse until retry succeeds.
                let mut b = 0usize;
                while b < slot.rt.hash_slots.len() {
                    let hs = slot.rt.hash_slots[b];
                    let matches_ctx = hs.h_ctxdma == h_object;
                    let matches_chn = hs.chn_num < 64 && (matched_chn_mask & (1u64 << hs.chn_num)) != 0;
                    if hs.in_use && hs.h_client == h_client && (matches_ctx || matches_chn) {
                        owned = true;
                        if pramin_write_words(pci, slot.rt.instmem_phys + (b as u64) * 8, &zero)
                            .is_ok()
                        {
                            slot.rt.clear_hash_bucket(b);
                        } else {
                            failed = true;
                        }
                    }
                    b += 1;
                }
                let (found, retained) =
                    slot.rt.release_object_handles_if_unreferenced(h_client, h_object);
                owned |= found;
                // A record kept for a hash entry or a ContextDMA: the hardware can still reach the
                // object, so RM must not release what backs it.
                failed |= retained;
            }
            s_idx += 1;
        }
        if !failed {
            // A failed free keeps the record, so that controls still reach the GPU that holds the object.
            unregister_disp_object(h_client, h_object);
        }
        EvoFreeResult { owned, failed }
    }
}

/// Cleans up all EVO handles and channels owned by `h_client` when the RM client closes.
/// Quarantines any channel that fails to reach `DEALLOC` along with its backing handles.
#[inline(never)]
pub(crate) unsafe fn free_client(h_client: u32) -> EvoFreeResult {
    unsafe {
        if h_client == 0 {
            return EvoFreeResult {
                owned: false,
                failed: false,
            };
        }
        let mut owned = false;
        let mut failed = false;
        let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
        let zero = [0u32; 2];
        let mut s_idx = 0usize;
        while s_idx < MAX_EVO_GPUS {
            let slot = &mut *base.add(s_idx);
            if slot.quarantines(h_client, None) {
                owned = true;
                failed = true;
            } else if slot.rt.active && !slot.pci.is_null() {
                let pci = slot.pci;
                let mut slot_failed = false;
                let mut i = 0;
                while i < slot.rt.channels.len() {
                    if slot.rt.channels[i].in_use && slot.rt.channels[i].h_client == h_client {
                        owned = true;
                        let ch = slot.rt.channels[i];
                        if !quiesce_channel(
                            pci,
                            ch.chnctl_reg,
                            ch.chn_num,
                            ch.chn_num == 0,
                            ch.is_dma,
                            slot.rt.gop_core_in_place,
                        ) {
                            slot_failed = true;
                            failed = true;
                        }
                    }
                    i += 1;
                }
                if slot_failed {
                    // Keep channel reservations (including Core 0), hash buckets, ctxdmas, and
                    // backing mem records intact until every channel reaches DEALLOC and all
                    // hash entries are confirmed cleared.
                    s_idx += 1;
                    continue;
                }
                let mut b = 0;
                while b < slot.rt.hash_slots.len() {
                    if slot.rt.hash_slots[b].in_use && slot.rt.hash_slots[b].h_client == h_client {
                        owned = true;
                        if pramin_write_words(pci, slot.rt.instmem_phys + (b as u64) * 8, &zero)
                            .is_ok()
                        {
                            slot.rt.clear_hash_bucket(b);
                        } else {
                            failed = true;
                        }
                    }
                    b += 1;
                }
                i = 0;
                while i < slot.rt.channels.len() {
                    if slot.rt.channels[i].in_use && slot.rt.channels[i].h_client == h_client {
                        owned = true;
                        let chn = slot.rt.channels[i].chn_num as u8;
                        if !slot.rt.has_hash_refs_for_channel(h_client, chn) {
                            slot.rt.channels[i].in_use = false;
                        }
                    }
                    i += 1;
                }
                i = 0;
                while i < slot.rt.ctxdmas.len() {
                    if slot.rt.ctxdmas[i].in_use && slot.rt.ctxdmas[i].h_client == h_client {
                        owned = true;
                        let h_ctx = slot.rt.ctxdmas[i].h_ctxdma;
                        if !slot.rt.has_hash_refs_for_ctxdma(h_client, h_ctx) {
                            slot.rt.ctxdmas[i].in_use = false;
                        }
                    }
                    i += 1;
                }
                i = 0;
                while i < slot.rt.mems.len() {
                    if slot.rt.mems[i].in_use && slot.rt.mems[i].h_client == h_client {
                        owned = true;
                        let h_mem = slot.rt.mems[i].h_memory;
                        if !slot.rt.has_ctxdma_refs_for_mem(h_client, h_mem) {
                            slot.rt.mems[i].in_use = false;
                        }
                    }
                    i += 1;
                }
            }
            s_idx += 1;
        }
        if !failed {
            let objs = ptr::addr_of_mut!(EVO_DISP_OBJS) as *mut EvoDispObj;
            let mut o = 0usize;
            while o < MAX_EVO_DISP_OBJS {
                let e = &mut *objs.add(o);
                if e.in_use && e.h_client == h_client {
                    *e = EvoDispObj::empty();
                    owned = true;
                }
                o += 1;
            }
        }
        EvoFreeResult { owned, failed }
    }
}

/// Programs Maxwell GM200 VPLL for `head` (`0..4`) to `target` coefficients if not already locked.
#[inline(never)]
unsafe fn program_vpll(pci: *mut c_void, head: u32, target: EvoVpllCoeffs) -> Result<(), i32> {
    unsafe {
        let base = head * 0x800;
        let cfg_reg = REG_PDISP_VPLL0_CFG + base;
        let coeff_reg = REG_PDISP_VPLL0_COEFF + base;
        let ssd0_reg = REG_PDISP_VPLL0_SSD0 + base;
        let rem_vpll = REG_PDISP_CLK_REM_VPLL0 + base;

        // Enable PDISP head VPLL clock (`0x612200`) BEFORE programming & locking VPLL0,
        // keeping bit 1 (`0x0200_0002`) asserted so VPLL0 locks cleanly before SV2 resumes.
        let cur_rem = rd32_checked(pci, rem_vpll).map_err(|_| -5)?;
        if cur_rem == u32::MAX {
            return Err(-5);
        }
        if cur_rem != 0x0080_0040 {
            wr32_checked(pci, rem_vpll, 0x0080_0040).map_err(|_| -5)?;
            delay_us(20);
        }

        let cur_cfg = rd32_checked(pci, cfg_reg).map_err(|_| -5)?;
        let cur_coeff = rd32_checked(pci, coeff_reg).map_err(|_| -5)?;
        let cur_ssd0 = rd32_checked(pci, ssd0_reg).map_err(|_| -5)?;
        if cur_cfg == u32::MAX || cur_coeff == u32::MAX || cur_ssd0 == u32::MAX {
            return Err(-5);
        }

        if (cur_cfg & 0x0002_0000) == 0
            || cur_coeff != target.coeff_reg()
            || cur_ssd0 != target.ssd0_reg()
        {
            let cfg2_reg = REG_PDISP_VPLL0_CFG + base + 0x0c; // 0x61414c VPLL_CFG2
            let mut cfg = cur_cfg & !0x0001_0001; // clear SYNC_MODE & bit0 during re-lock
            cfg |= 0x0200_0002; // EN_LCKDET | power on
            wr32_checked(pci, cfg_reg, cfg).map_err(|_| -5)?;
            delay_us(20);
            wr32_checked(pci, coeff_reg, target.coeff_reg()).map_err(|_| -5)?;
            wr32_checked(pci, ssd0_reg, target.ssd0_reg()).map_err(|_| -5)?;
            // Match live GM200 `0x614148 = 0xf000_0000` and `0x61414c = 0x0000_0100` (SDM_EN=1, SSC_EN=0).
            wr32_checked(pci, cfg_reg + 0x08, 0xf000_0000).map_err(|_| -5)?;
            wr32_checked(pci, cfg2_reg, 0x0000_0100).map_err(|_| -5)?;
            // Enable VPLL + SYNC_MODE (`0x0201_0003`); on hot mode changes (where hardware
            // already ungated `0x61412c`), verify LOCK (bit 17 -> `0x0203_0003`).
            // On cold modeset after reset, hardware ungates `0x61412c` on SV2 resume.
            wr32_checked(pci, cfg_reg, cfg | 0x0001_0001).map_err(|_| -5)?;
            let gate = rd32_checked(pci, 0x61412c + base).map_err(|_| -5)?;
            if gate == u32::MAX {
                return Err(-5);
            }
            if (gate & 0x100) != 0 {
                let mut locked = false;
                let mut tries = 0u32;
                while tries < 200 {
                    let v = rd32_checked(pci, cfg_reg).map_err(|_| -5)?;
                    if v == u32::MAX {
                        return Err(-5);
                    }
                    if (v & 0x0002_0000) != 0 {
                        locked = true;
                        break;
                    }
                    delay_us(10);
                    tries += 1;
                }
                if !locked {
                    return Err(-110);
                }
            }
        }
        Ok(())
    }
}

/// Programs Maxwell GM200 SOR `sor` (`0..4`) TMDS clock, PLL, crossbar route, power, and lane seq.
/// `pad_macro` (`0..4`) selects the DCB pad macro (`or_mask.trailing_zeros()`), and `sor_proto`
/// (`1=SINGLE_TMDS_A`, `2=SINGLE_TMDS_B`, `5=DUAL_TMDS`) selects which sublink(s) are routed.
#[inline(never)]
unsafe fn program_sor_tmds(
    pci: *mut c_void,
    sor: u32,
    pad_macro: u32,
    sor_proto: u32,
    pclk_khz: u32,
    has_sor_crossbar: bool,
) -> Result<(), i32> {
    unsafe {
        let base = sor * 0x800;
        let rem_sor = REG_PDISP_CLK_REM_SOR0 + base;
        let pwr_reg = REG_PDISP_SOR0_PWR + base;
        let pll0_reg = REG_PDISP_SOR0_PLL0 + base;
        let pll1_reg = REG_PDISP_SOR0_PLL1 + base;
        let pll2_reg = REG_PDISP_SOR0_PLL2 + base;
        let pll3_reg = REG_PDISP_SOR0_PLL3 + base;
        let lane_seq = REG_PDISP_SOR0_LANE_SEQ_CTL + base;
        let dual_link = sor_proto == 5 || (sor_proto == 0 && pclk_khz > 165_000);
        let use_link_a = sor_proto != 2;
        let use_link_b = sor_proto == 2 || dual_link;

        // GM200 TMDS SOR OnInt2 drive current, pre-emphasis, pad power-on, and analog PLL
        // (`0x61c00c..0x61c018`, verified against GM200 VBIOS IED OnInt2 and `_nv056929rm`/`_nv025760rm`).
        let dc = if pclk_khz > 65_000 { 0x35u32 } else { 0x34u32 };
        let dc4 = dc | (dc << 8) | (dc << 16) | (dc << 24);
        wr32_checked(pci, 0x61c118 + base, dc4).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c11c + base, dc).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c198 + base, dc4).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c19c + base, dc).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c120 + base, 0).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c1a0 + base, 0).map_err(|_| -5)?;

        let pad_ctl = 0x61c138 + base;
        let cur_pad = rd32_checked(pci, pad_ctl).map_err(|_| -5)?;
        if cur_pad == u32::MAX {
            return Err(-5);
        }
        wr32_checked(pci, pad_ctl, (cur_pad & 0xffff_f00c) | 0x0000_0222).map_err(|_| -5)?;

        // Configure SOR TMDS analog PLL (`0x61c00c..0x61c018`).
        wr32_checked(pci, pll0_reg, 0x0100_0000).map_err(|_| -5)?;
        wr32_checked(pci, pll1_reg, 0x0000_0d00).map_err(|_| -5)?;
        wr32_checked(pci, pll2_reg, 0x0002_0000).map_err(|_| -5)?;
        wr32_checked(pci, pll3_reg, 0x0024_5af8).map_err(|_| -5)?;
        delay_us(50);
        wr32_checked(pci, pad_ctl, 0x3800_0220).map_err(|_| -5)?;

        // Enable SOR TMDS clock (`0x612300`): `BYPASS_NONE` (`bits[17:16]=0`, `_nv022680rm`) +
        // `FEEDBACK_DIV=10` (TMDS, `_nv057153rm`) + normal clock enable (`0x40`, dual-link sets bit 25).
        let rem_val = if dual_link { 0x02a8_0040 } else { 0x00a8_0040 };
        wr32_checked(pci, rem_sor, rem_val).map_err(|_| -5)?;
        // `NV_PDISP_CLK_REM_LINK_CTRL(link)` (`0x612308 + link * 0x80`, `_nv024560rm`/`_nv024628rm`):
        // only program the SOR crossbar route on DCB 4.1 boards (`has_sor_crossbar`), avoiding
        // crossbar writes on DCB 4.0 (Maxwell1) where stock does not assign SOR crossbar routes.
        if has_sor_crossbar {
            let macro_idx = pad_macro.min(3);
            let link0 = 0x612308 + macro_idx * 0x100;
            let link1 = 0x612388 + macro_idx * 0x100;
            let mut cleared_l1 = false;
            if use_link_a {
                let cur_l0 = rd32_checked(pci, link0).map_err(|_| -5)?;
                if cur_l0 == u32::MAX {
                    return Err(-5);
                }
                let l0 = (cur_l0 & 0xffff_f0e0) | 0x0000_0800 | (sor + 1);
                wr32_checked(pci, link0, l0).map_err(|_| -5)?;
            }
            if use_link_b {
                let cur_l1 = rd32_checked(pci, link1).map_err(|_| -5)?;
                if cur_l1 == u32::MAX {
                    return Err(-5);
                }
                let l1 = (cur_l1 & 0xffff_f0e0) | 0x0000_0800 | (sor + 1) | 0x10;
                wr32_checked(pci, link1, l1).map_err(|_| -5)?;
            } else if use_link_a {
                // Single-link A on this pad macro: clear sublink B crossbar route only if it
                // previously pointed at this SOR so another output on sublink B is not disturbed.
                let cur_l1 = rd32_checked(pci, link1).map_err(|_| -5)?;
                if cur_l1 == u32::MAX {
                    return Err(-5);
                }
                if (cur_l1 & 0x0f) == (sor + 1) {
                    wr32_checked(pci, link1, (cur_l1 & 0xffff_f0e0) | 0x0000_0800)
                        .map_err(|_| -5)?;
                    cleared_l1 = true;
                }
            }
            delay_us(100);
            if use_link_a {
                let cur_l0 = rd32_checked(pci, link0).map_err(|_| -5)?;
                if cur_l0 == u32::MAX {
                    return Err(-5);
                }
                wr32_checked(pci, link0, (cur_l0 & 0xffff_0fff) | 0x0000_4000).map_err(|_| -5)?;
            }
            if use_link_b || cleared_l1 {
                let cur_l1 = rd32_checked(pci, link1).map_err(|_| -5)?;
                if cur_l1 == u32::MAX {
                    return Err(-5);
                }
                wr32_checked(pci, link1, (cur_l1 & 0xffff_0fff) | 0x0000_4000).map_err(|_| -5)?;
            }
        }

        // Wait for SOR sequencer idle (`NV_PDISP_SOR_SEQ_CTL` `0x61c030` bit 28 == 0, `_nv057213rm`).
        let seq_ctl = 0x61c030 + base;
        let mut seq_idle = false;
        let mut tries = 0u32;
        while tries < 1000 {
            let v = rd32_checked(pci, seq_ctl).map_err(|_| -5)?;
            if v == u32::MAX {
                return Err(-5);
            }
            if (v & 0x1000_0000) == 0 {
                seq_idle = true;
                break;
            }
            delay_us(10);
            tries += 1;
        }
        if !seq_idle {
            return Err(-110);
        }

        // Program SOR power sequencer microcode (`0x61c040..0x61c07c` + `0x61c030`, GM200 VBIOS IED + `_nv057056rm`).
        const SEQ_INST: [u32; 16] = [
            0x1f0b_0000, 0x060a_0000, 0x0608_0000, 0x0604_2000,
            0x0000_8000, 0x0000_8000, 0x0000_8000, 0x0000_8000,
            0x0000_2000, 0x1f00_2000, 0x1f0c_0000, 0x1f0a_0000,
            0x1f0b_8000, 0x1f0b_8000, 0x1f0b_8000, 0x1f0b_8000,
        ];
        let mut s = 0usize;
        while s < SEQ_INST.len() {
            wr32_checked(pci, 0x61c040 + base + (s as u32) * 4, SEQ_INST[s]).map_err(|_| -5)?;
            s += 1;
        }
        let cur_seq = rd32_checked(pci, seq_ctl).map_err(|_| -5)?;
        if cur_seq == u32::MAX {
            return Err(-5);
        }
        wr32_checked(pci, seq_ctl, (cur_seq & 0xbfff_000f) | 0x0000_8800).map_err(|_| -5)?;

        let r130 = rd32_checked(pci, 0x61c130 + base).map_err(|_| -5)?;
        let r1b0 = rd32_checked(pci, 0x61c1b0 + base).map_err(|_| -5)?;
        let r5bc = rd32_checked(pci, 0x61c5bc + base).map_err(|_| -5)?;
        if r130 == u32::MAX || r1b0 == u32::MAX || r5bc == u32::MAX {
            return Err(-5);
        }
        wr32_checked(pci, 0x61c130 + base, (r130 & 0xffbf_f0ff) | 0x0040_0600).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c1b0 + base, (r1b0 & 0xffbf_f0ff) | 0x0040_0600).map_err(|_| -5)?;
        wr32_checked(pci, 0x61c5bc + base, (r5bc & 0x0000_ffff) | 0x0214_0000).map_err(|_| -5)?;

        // Power up SOR normal state (`0x8000_0001` = TRIGGER | MODE=NORMAL | NORMAL_STATE=PU,
        // per `_nv024851rm` `0x3b7316` — must clear bit 28 `MODE=SAFE` and bits 17:16 `SAFE_STATE`).
        let cur_pwr = rd32_checked(pci, pwr_reg).map_err(|_| -5)?;
        if cur_pwr == u32::MAX {
            return Err(-5);
        }
        if (cur_pwr & 0x9003_0003) != 0x0000_0001 {
            wr32_checked(pci, pwr_reg, 0x8000_0001).map_err(|_| -5)?;
            let mut pwr_done = false;
            tries = 0;
            while tries < 1000 {
                let p = rd32_checked(pci, pwr_reg).map_err(|_| -5)?;
                let q = rd32_checked(pci, seq_ctl).map_err(|_| -5)?;
                if p == u32::MAX || q == u32::MAX {
                    return Err(-5);
                }
                if (p & 0x8000_0000) == 0 && (q & 0x1000_0000) == 0 {
                    pwr_done = true;
                    break;
                }
                delay_us(10);
                tries += 1;
            }
            if !pwr_done {
                return Err(-110);
            }
        }

        // Ensure TMDS lanes are powered up (`POWER_STATE_UP` = bit 14 clear, matching live 0x0004_1eb0).
        let cur_lane = rd32_checked(pci, lane_seq).map_err(|_| -5)?;
        if cur_lane == u32::MAX {
            return Err(-5);
        }
        if cur_lane == 0 || (cur_lane & 0x0000_4000) != 0 || (cur_lane & 0x8000_0000) != 0 {
            let target_lane = if cur_lane == 0 {
                0x8004_1eb0
            } else {
                (cur_lane & !0x0000_4000) | 0x8000_0000
            };
            wr32_checked(pci, lane_seq, target_lane).map_err(|_| -5)?;
            let mut lane_done = false;
            tries = 0;
            while tries < 1000 {
                let l = rd32_checked(pci, lane_seq).map_err(|_| -5)?;
                if l == u32::MAX {
                    return Err(-5);
                }
                if (l & 0x8000_0000) == 0 {
                    lane_done = true;
                    break;
                }
                delay_us(10);
                tries += 1;
            }
            if !lane_done {
                return Err(-110);
            }
        }
        Ok(())
    }
}

#[inline(always)]
unsafe fn rmw_same(pci: *mut c_void, reg: u32) {
    unsafe { wr32(pci, reg, rd32(pci, reg)) }
}

/// Pascal GP102+ single-link TMDS supervisor-2 work for `head`/`sor`, following the stock
/// 580.196.07 BAR0 sequence on a Quadro P400 (`[T]`, 1920x1080@60 on DFP-1 = SOR0, head 3).
/// `gop_takeover`: this GPU's Core was taken over from the GOP (`EvoRuntimeState::
/// gop_core_in_place`).
unsafe fn pascal_sv2_tmds(
    pci: *mut c_void,
    head: u32,
    sor: u32,
    pad_macro: u32,
    sublink_b: bool,
    pclk_khz: u32,
    gop_takeover: bool,
) -> Result<(), i32> {
    unsafe {
        let hb = head * 0x800;
        let sb = sor * 0x800;
        let (coeff, sdm) = gp10x_vpll_coeffs(pclk_khz).ok_or(-22)?;
        wr32(pci, 0x6100bc + hb, 0x0033_3f85);
        wr32(pci, 0x6100c0 + hb, rd32(pci, 0x6100c0 + hb) | 0x5);
        // 0x610044 + head, 0x62c03c + head, 0x62c064 + head and 0x62502c are NOT written: stock
        // programs mode-dependent isochronous/fetch values there (P400: 0x47/0x287/0x17 at 148.5 MHz,
        // 0x3a/0x1fe/0x15 at 135 MHz, ...). Copying the 1080p constants made 119/135/146.25 MHz
        // flicker; nouveau leaves them at their reset values.
        wr32(pci, 0xe90c, rd32(pci, 0xe90c) | 0x0800_0000);
        // VPLL (head): SDM, coefficients, then CFG2 SDM enables.
        wr32(pci, 0x614150 + hb, sdm);
        wr32(pci, 0x614144 + hb, coeff);
        wr32(pci, 0x61414c + hb, rd32(pci, 0x61414c + hb) | 0x900);
        // SOR TMDS drive current of the ACTIVE sublink only (A: 0x61c118.., B: 0x61c198..),
        // stock leaves the other sublink's registers alone (P400 traces: DFP-1/A, DFP-3/B on
        // SOR0, DFP-5/B on SOR1). Stock (static analysis, `_nv057143rm`) writes the per-lane
        // drive bytes at `0x61c118 + (sor * 0x10 + sublink) * 0x80` and `+0x8`, a fixed TMDS
        // drive, not the DP swing table. <= 165 MHz: the P400 stock values (BAR0 trace,
        // 119-148.5 MHz). Above: the GTX 1060 stock values at 241.5 MHz (stock driver readback,
        // SOR0 sublink B: drive `0x3f3f3f3f`, `0x3f`, preemphasis `0x05050505`,
        // `0x61c144`/`0x61c1c4` top byte `0x34`). [G] The 165 MHz split: the only stock data
        // points lie on either side of it.
        let (lanes, lane4, pre, slew) = if pclk_khz > 165_000 {
            (0x3f3f_3f3f, 0x3f, 0x0505_0505, 0x3400_0000)
        } else {
            (0x2020_2020, 0x20, 0, 0x4400_0000)
        };
        let drv = if sublink_b { 0x61c198 } else { 0x61c118 } + sb;
        wr32(pci, drv, lanes);
        wr32(pci, drv + 4, lane4);
        wr32(pci, drv + 8, pre);
        wr32(pci, 0x61c144 + sb, (rd32(pci, 0x61c144 + sb) & 0x00ff_ffff) | slew);
        wr32(pci, 0x61c1c4 + sb, (rd32(pci, 0x61c1c4 + sb) & 0x00ff_ffff) | slew);
        let pad = rd32(pci, 0x61c138 + sb);
        if pad == u32::MAX || pad >> 20 == 0xbad {
            return Err(-5);
        }
        wr32(pci, 0x61c138 + sb, (pad & !0xf) | 0x2);
        wr32(pci, 0x61c00c + sb, 0x0505_0000);
        wr32(pci, 0x61c010 + sb, 0x0000_0d00);
        wr32(pci, 0x61c1b8 + sb, 0x4800_0500);
        wr32(pci, 0x61c014 + sb, 0x0002_0000);
        // TODO: bits 6:3 and 9 of 0x61c018 are per-lane board data (stock, static analysis:
        // `_nv057210rm` builds them from per-lane booleans the HAL fills from the board's DCB
        // pad-link data): P400 stock `0x00245af8`, GTX 1060 stock `0x00245888`, both TMDS.
        // Derive them from the DCB once the field is mapped. Observed on GTX 1060: the P400
        // value does not affect colour.
        wr32(pci, 0x61c018 + sb, 0x0024_5af8);
        delay_us(50);
        wr32(pci, 0x61c138 + sb, (pad & !0x2f0f) | 0x0400);
        // SOR clock: keep the low link/PLL bits, set bits 17:16.
        let rem = REG_PDISP_CLK_REM_SOR0 + sb;
        let rem_v = rd32(pci, rem) | 0x0003_0000;
        wr32(pci, rem, rem_v);
        rmw_same(pci, 0x61c1b0 + sb);
        // Link routing: CLK_REM_LINK_CTRL of pad macro `pad_macro`, pad link A (+0) or B (+0x80),
        // route byte = (SOR + 1) | 0x30 for sublink B. Stock step sequence on all three P400
        // outputs: 0x880, 0x080, 0x400, 0x600, 0x480, 0x500 | route (0x612308 = 0x501,
        // 0x612388 = 0x531 for SOR0, 0x612488 = 0x532 for SOR1).
        let (link_reg, route) = gp10x_tmds_link_route(pad_macro, sor, sublink_b);
        for v in [0x880 | route, 0x080 | route, 0x400 | route, 0x600 | route, 0x480 | route, 0x500 | route] {
            wr32(pci, link_reg, (rd32(pci, link_reg) & !0xfff) | v);
            delay_us(20);
        }
        // Sublink A: 0x4000 on both pad controls; sublink B: only on 0x61c1b0 (stock).
        if !sublink_b {
            wr32(pci, 0x61c130 + sb, rd32(pci, 0x61c130 + sb) | 0x4000);
        }
        wr32(pci, 0x61c1b0 + sb, rd32(pci, 0x61c1b0 + sb) | 0x4000);
        const SEQ_INST: [u32; 16] = [
            0x1f0b_0000, 0x060a_0000, 0x0608_0000, 0x0604_2000,
            0x0000_8000, 0x0000_8000, 0x0000_8000, 0x0000_8000,
            0x0000_2000, 0x1f00_2000, 0x1f0c_0000, 0x1f0a_0000,
            0x1f0b_8000, 0x1f0b_8000, 0x1f0b_8000, 0x1f0b_8000,
        ];
        for (i, w) in SEQ_INST.iter().enumerate() {
            wr32(pci, 0x61c040 + sb + (i as u32) * 4, *w);
        }
        wr32(pci, 0x61c130 + sb, rd32(pci, 0x61c130 + sb) | 0x0040_0600);
        wr32(pci, 0x61c1b0 + sb, rd32(pci, 0x61c1b0 + sb) | 0x00c0_0600);
        wr32(pci, rem, rem_v);
        wr32(pci, 0x61c1b8 + sb, rd32(pci, 0x61c1b8 + sb) | 0x8000_0000);
        rmw_same(pci, 0x612200 + hb);
        rmw_same(pci, 0x616798 + hb);
        // Bits 22:20 step 1 -> 2 (stock 0x009b7080 -> 0x00ab7080).
        wr32(pci, rem, (rem_v & !0x0070_0000) | 0x0020_0000);
        rmw_same(pci, 0x61630c + hb);
        pascal_pad_cycle(pci);
        let mut i = 0u32;
        while i < 3 {
            rmw_same(pci, 0x620018 + i * 0x800);
            wr32(pci, 0x620028 + i * 0x800, 0);
            wr32(pci, 0x620034 + i * 0x800, 0);
            i += 1;
        }
        // GOP takeover: the TMDS pad data path of a SOR the GOP never lit (`0x61c0e8 + sor *
        // 0x800`, `0x61c0ec + sor * 0x800`; SOR1 = `0x61c8e8` / `0x61c8ec`). Stock leaves bit 0
        // of the first clear and the second at `0x3ff` on its HDMI SOR (stock driver readback
        // on GTX 1060: `0x8d111a20` / `0x3ff`; the idle SOR reads `0x8d111a21` / 0). Observed on
        // GTX 1060 as boot display: with bit 0 set or the second register 0 every colour channel
        // is inverted; both writes together give correct colour. RM neither writes nor reads
        // these registers (static analysis), so stock reaches them through the SOR pad hardware
        // sequencer on a cold power-up ([G]), which a takeover cannot replay safely. Written
        // directly here, as the stock end state. The cold path (P400) is unchanged.
        if gop_takeover {
            wr32(pci, 0x61c0e8 + sb, rd32(pci, 0x61c0e8 + sb) & !1);
            wr32(pci, 0x61c0ec + sb, 0x3ff);
        }
        let after = rd32(pci, 0x61c004 + sb);
        if after == u32::MAX || after >> 20 == 0xbad {
            return Err(-5);
        }
        Ok(())
    }
}

/// Pascal GP102+ supervisor pump. Stock 580.196.07 (Quadro P400 trace): SV1 = ack, clear
/// `0x619494` and every head's `0x610798`, restart; SV2 = ack, program VPLL/SOR, *no* restart;
/// SV3 = ack, OnInt3 clears, per-head/SOR state, restart, `0x619494 = 8`.
///
/// `gop`: this GPU's Core was taken over from the GOP (`pascal_sv2_tmds`).
#[allow(clippy::too_many_arguments)]
unsafe fn service_supervisor_pascal(
    pci: *mut c_void,
    head: u32,
    sor: u32,
    pad_macro: u32,
    sublink_b: bool,
    enable_mode: u32,
    pclk_khz: u32,
    gop: bool,
) -> i32 {
    unsafe {
        let program = enable_mode == 1 && pclk_khz != 0;
        let hb = head * 0x800;
        let sb = sor * 0x800;
        let mut seen = 0u32;
        let mut sv2_err = 0i32;
        let mut iter = 0u32;
        let mut rc = -110;
        while iter < 20000 {
            let Ok(sv) = rd32_checked(pci, REG_PDISP_DSI_RM_INTR_SV) else {
                return -5;
            };
            if sv == u32::MAX {
                return -5;
            }
            if sv & 0x1 != 0 {
                seen |= 1;
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x1);
                wr32(pci, 0x619494, 0);
                let mut h = 0u32;
                while h < 4 {
                    wr32(pci, 0x610798 + h * 0x800, 0);
                    h += 1;
                }
                resume_supervisor(pci);
            } else if sv & 0x2 != 0 {
                seen |= 2;
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x2);
                if program {
                    let tmds = pascal_sv2_tmds(pci, head, sor, pad_macro, sublink_b, pclk_khz, gop);
                    if let Err(e) = tmds {
                        sv2_err = e;
                    }
                }
                // Stock leaves the SV2 restart to its display falcon (no 0x6101d0 write in the
                // BAR0 trace); without that falcon, restart it here as nouveau does.
                resume_supervisor(pci);
            } else if sv & 0x4 != 0 {
                seen |= 4;
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x4);
                if program {
                    rmw_same(pci, 0x61c10c + sb);
                    rmw_same(pci, 0x616600 + hb);
                    // Only this head's routes change: another lit head keeps what the Core
                    // still gives it. The Core already shows the new owners here (stock reads
                    // 0x640200 in SV3 as well).
                    let mut owners = [0u32; 4];
                    let mut s = 0u32;
                    while s < 4 {
                        // A failed read (all ones) keeps the routes that name this SOR.
                        owners[s as usize] = rd32(pci, 0x640200 + s * 0x20) & 0xf;
                        s += 1;
                    }
                    wr32(pci, 0x619e0c + head * 0x10, 0);
                    let mut i = 0u32;
                    while i < 4 {
                        let reg = 0x619e08 + i * 0x10;
                        // SOR/sublink bitmask: bit 4 * SOR + (B ? 1 : 3) (stock: SOR0/A 0x8,
                        // SOR0/B 0x2, SOR1/B 0x20).
                        let route = if i == head {
                            gp10x_sv3_or_route(sor, sublink_b)
                        } else {
                            gp10x_sv3_other_route(rd32(pci, reg), i, sor, owners)
                        };
                        wr32(pci, reg, route);
                        i += 1;
                    }
                    // Stock, enabling head 3: 0x619e34 goes to 0, 0x619e04 to 1, and the words
                    // of heads 1 and 2 are written back as read.
                    if head != 0 {
                        wr32(pci, 0x619e04 + head * 0x10, 0);
                    }
                    wr32(pci, 0x619e04, 1);
                    wr32(pci, 0x6100bc + hb, 0x0033_3f85);
                    wr32(pci, 0x6100c0 + hb, rd32(pci, 0x6100c0 + hb) & !0x5);
                    wr32(pci, 0x619480, rd32(pci, 0x619480) | 0x4000);
                }
                let mut h = 0u32;
                while h < 4 {
                    wr32(pci, 0x610798 + h * 0x800, 0);
                    h += 1;
                }
                resume_supervisor(pci);
                wr32(pci, 0x619494, 8);
            } else {
                let exc = rd32(pci, 0x61009c);
                if exc == u32::MAX || exc & 0x1 != 0 {
                    display_note(pci, 0x4556_001e, exc);
                    // GP102+ exception details: 0x6111f0 + chid * 12 (method/type, data, info).
                    display_note(pci, 0x4556_001d, rd32(pci, 0x6111f0));
                    rc = -5;
                    break;
                }
                let put = rd32(pci, REG_PDISP_USER_BASE);
                let get = rd32(pci, REG_PDISP_USER_BASE + 4);
                let done = put == get
                    && if enable_mode == 1 { seen & 0x6 == 0x6 } else { seen & 0x4 != 0 || (seen == 0 && iter >= 200) };
                if done {
                    rc = 0;
                    break;
                }
                delay_us(50);
            }
            iter += 1;
        }
        display_note(pci, 0x4556_001f, (seen << 24) | (rc as u32 & 0xffff));
        if rc == 0 && sv2_err != 0 {
            return sv2_err;
        }
        rc
    }
}

/// Resumes EVO supervisor state machine via `NV_PDISP_DSI_SUPERVISOR_HEAD(0..3)` +
/// `NV_PDISP_DSI_SUPERVISOR_MAIN` (`0x6101d0`, `_nv022940rm`).
#[inline(never)]
unsafe fn resume_supervisor(pci: *mut c_void) {
    unsafe {
        let mut h = 0u32;
        while h < 4 {
            wr32(pci, REG_PDISP_DSI_SUPERVISOR_HEAD0 + h * 0x800, 0);
            h += 1;
        }
        wr32(pci, REG_PDISP_DSI_SUPERVISOR_MAIN, 0x8000_0000);
        let mut tries = 0u32;
        while tries < 2000 {
            if (rd32(pci, REG_PDISP_DSI_SUPERVISOR_MAIN) & 0x8000_0000) == 0 {
                break;
            }
            delay_us(10);
            tries += 1;
        }
    }
}

/// Synchronously pumps EVO v02_05 Supervisor interrupts SV1 -> SV2 -> SV3 after a Core `UPDATE`.
/// `enable_word`:
/// - bits `[7:0]` (`enable_mode`): `0` = flip/ISO-only SV service (keep active state),
///   `1` = head enable (program VPLL + SOR TMDS and mark head active; requires SV2+SV3),
///   `2` = head disable/detach (mark head inactive).
/// - bits `[15:8]` (`sor_proto`): optional `NV957D` SOR protocol (`1=SINGLE_TMDS_A`,
///   `2=SINGLE_TMDS_B`, `5=DUAL_TMDS`); falls back to DCB output protocol when 0.
/// Returns `0` on completion, `-22` (`-EINVAL`) for out-of-range pixel clocks, or `-110` (`-ETIMEDOUT`).
#[inline(never)]
pub(crate) unsafe fn service_supervisor(
    gpu_id: u32,
    head: u32,
    sor: u32,
    dpy_id: u32,
    pclk_khz: u32,
    enable_word: u32,
) -> i32 {
    unsafe {
        if head >= 4 || sor >= 4 {
            return -19;
        }
        let Some(slot) = slot_for_gpu_mut(gpu_id) else {
            return -19;
        };
        if !slot.rt.active || slot.pci.is_null() {
            return -19;
        }
        let enable_mode = enable_word & 0xff;
        let proto_hint = (enable_word >> 8) & 0xff;
        let vpll_target = if enable_mode == 1 {
            match EvoVpllCoeffs::try_compute(pclk_khz) {
                Some(c) => Some(c),
                None => return -22,
            }
        } else {
            None
        };
        let target_dpy = if dpy_id != 0 {
            dpy_id
        } else {
            slot.topo.sor_assign[sor as usize]
        };
        let (pad_macro, sor_proto) = if let Some((out_idx, out)) =
            slot.topo.board.output_for_dpy_id(target_dpy)
        {
            let pm = if out.entry.or_mask != 0 {
                out.entry.or_mask.trailing_zeros()
            } else {
                sor
            };
            let p = if proto_hint != 0 {
                proto_hint
            } else {
                slot.topo.board.or_protocol_for_output(out_idx)
            };
            (pm, p)
        } else {
            (sor, if proto_hint != 0 { proto_hint } else { 1 })
        };
        let has_sor_crossbar = slot.topo.has_sor_crossbar();
        let pci = slot.pci;
        if slot.rt.pascal {
            // DCB link field 2 = sublink B (SOR protocol SINGLE_TMDS_B = 2).
            let sublink_b = sor_proto == 2;
            let power_failed = enable_mode == 1 && !pascal_sor_power_up(pci, &slot.rt, sor);
            if power_failed {
                // Power-up not confirmed: note `0x4556_0064 + sor` = `0x61c004`.
                display_note(pci, 0x4556_0064 + sor, rd32(pci, 0x61c004 + sor * 0x800));
            }
            let gop = slot.rt.gop_core_in_place;
            // The update is already submitted: it is serviced through SV3 either way, and a
            // SOR whose power-up was not confirmed then fails the enable (`-EIO`) instead of
            // reporting the head active.
            let rc = service_supervisor_pascal(
                pci,
                head,
                sor,
                pad_macro,
                sublink_b,
                enable_mode,
                pclk_khz,
                gop,
            );
            let rc = if rc == 0 && power_failed { -5 } else { rc };
            if rc == 0 {
                if enable_mode == 1 {
                    slot.topo.set_head_active(head, target_dpy, true);
                } else if enable_mode == 2 {
                    slot.topo.set_head_active(head, 0, false);
                }
            } else if enable_mode == 1 {
                // The update (with SOR_SET_CONTROL) was submitted: keep the attempted display
                // pending detach so its SOR stays reserved until a confirmed detach.
                slot.topo.clear_head_active_keep_attempted_sor(head, target_dpy);
            }
            return rc;
        }
        let mut sv_seen = 0u32;
        let mut sv2_err: Option<i32> = None;
        let mut iter = 0u32;
        let idle_iters = if enable_mode == 1 && pclk_khz > 0 {
            200
        } else {
            40
        };
        let mut rc = -110i32;
        while iter < 10000 {
            let sv = match rd32_checked(pci, REG_PDISP_DSI_RM_INTR_SV) {
                Ok(v) if v != u32::MAX => v,
                _ => {
                    rc = -5;
                    break;
                }
            };
            if (sv & 0x1) != 0 {
                // SV1: pre-modeset preparation
                sv_seen |= 0x1;
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x1);
                resume_supervisor(pci);
            } else if (sv & 0x2) != 0 {
                // SV2: program VPLL & SOR TMDS clocks/pads; record any timeout/MMIO error
                // while still acknowledging & resuming SV2 so the supervisor never hangs.
                sv_seen |= 0x2;
                if let Some(vpll) = vpll_target {
                    if let Err(e) = program_vpll(pci, head, vpll).and_then(|()| {
                        program_sor_tmds(pci, sor, pad_macro, sor_proto, pclk_khz, has_sor_crossbar)
                    }) {
                        sv2_err = Some(e);
                    }
                }
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x2);
                resume_supervisor(pci);
            } else if (sv & 0x4) != 0 {
                // SV3: post-modeset completion — OnInt3 clear + ensure SOR power/lanes are up.
                sv_seen |= 0x4;
                if vpll_target.is_some() {
                    let sbase = sor * 0x800;
                    let hbase = head * 0x800;
                    wr32(pci, 0x61c10c + sbase, rd32(pci, 0x61c10c + sbase) & !1u32);
                    wr32(pci, 0x616600 + hbase, rd32(pci, 0x616600 + hbase) & !1u32);
                }
                wr32(pci, REG_PDISP_DSI_RM_INTR_SV, 0x4);
                resume_supervisor(pci);
            } else {
                // Check for a Core exception BEFORE accepting ring completion so an idle ring
                // cannot mask a detected Core exception or dead-device BAR0 read.
                let exc = match rd32_checked(pci, 0x61009c) {
                    Ok(v) if v != u32::MAX => v,
                    _ => {
                        rc = -5;
                        break;
                    }
                };
                if (exc & 0x1) != 0 {
                    rc = -5;
                    break;
                }
                // Check if Core channel has drained (GET == PUT) and no SV pending.
                // For head enable (`enable_mode == 1`), require both SV2 (VPLL/SOR programming)
                // and SV3 (completion) so we never report success without programming clocks.
                let (Ok(put), Ok(get)) = (
                    rd32_checked(pci, REG_PDISP_USER_BASE),
                    rd32_checked(pci, REG_PDISP_USER_BASE + 4),
                ) else {
                    rc = -5;
                    break;
                };
                if put == u32::MAX || get == u32::MAX {
                    rc = -5;
                    break;
                }
                let done = if enable_mode == 1 {
                    put == get && (sv_seen & 0x6) == 0x6
                } else {
                    put == get && ((sv_seen & 0x4) != 0 || (sv_seen == 0 && iter >= idle_iters))
                };
                if done {
                    rc = 0;
                    break;
                }
                delay_us(50);
            }
            iter += 1;
        }
        if rc == -110 {
            let exc_ok = rd32_checked(pci, 0x61009c)
                .is_ok_and(|v| v != u32::MAX && (v & 0x1) == 0);
            if exc_ok {
                if let (Ok(put), Ok(get)) = (
                    rd32_checked(pci, REG_PDISP_USER_BASE),
                    rd32_checked(pci, REG_PDISP_USER_BASE + 4),
                ) {
                    if put != u32::MAX && get != u32::MAX {
                        let done = if enable_mode == 1 {
                            put == get && (sv_seen & 0x6) == 0x6
                        } else {
                            put == get && (sv_seen & 0x4) != 0
                        };
                        if done {
                            rc = 0;
                        }
                    }
                }
            }
        }
        if rc == 0 {
            rc = sv2_err.unwrap_or(0);
        }
        if rc == 0 {
            if enable_mode == 1 {
                slot.topo.set_head_active(head, target_dpy, true);
            } else if enable_mode == 2 {
                slot.topo.set_head_active(head, 0, false);
            }
        } else if enable_mode == 1 {
            // As on Pascal: the update was submitted, so the attempted display keeps its SOR.
            slot.topo.clear_head_active_keep_attempted_sor(head, target_dpy);
        }
        rc
    }
}

/// Reads live EVO v02_05 `NV_PDISP_RG_DPCA(head)` (`0x616340 + head * 0x800`): bits `[31:16]`
/// frame counter, bits `[15:0]` current scanline.
#[inline(never)]
pub(crate) unsafe fn read_rg_dpca(gpu_id: u32, head: u32) -> u32 {
    unsafe {
        if head >= 4 {
            return 0;
        }
        let Some(slot) = slot_for_gpu_mut(gpu_id) else {
            return 0;
        };
        if !slot.rt.active || slot.pci.is_null() {
            return 0;
        }
        rd32(slot.pci, REG_PDISP_RG0_DPCA + head * 0x800)
    }
}

/// Dispatches `NV0073` RM control commands against live pre-GSP VBIOS DCB & PMGR I2C hardware.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`.
#[inline(never)]
pub(crate) unsafe fn try_handle_nv0073_ctrl(
    gpu_id_hint: Option<u32>,
    cmd: u32,
    params: &mut [u8],
) -> Option<u32> {
    unsafe {
        let slot = if let Some(gpu_id) = gpu_id_hint {
            slot_for_gpu_mut(gpu_id)?
        } else {
            let base = ptr::addr_of_mut!(EVO_SLOTS) as *mut EvoGpuSlot;
            let mut found = None;
            let mut i = 0usize;
            while i < MAX_EVO_GPUS {
                let s = &*base.add(i);
                if s.topo.initialized && !s.pci.is_null() {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(i);
                }
                i += 1;
            }
            &mut *base.add(found?)
        };
        let pci = slot.pci;
        if !slot.topo.initialized || pci.is_null() {
            return None;
        }
        let mut io = EvoPciBar0 { pci };
        let mut delay = |us: u32| {
            let _ = crate::scheduling::LinuxScheduling.delay_us(us);
        };
        slot.topo
            .handle_nv0073_ctrl(cmd, params, Some(&mut io), &mut delay)
    }
}

#[cfg(test)]
mod gop_takeover_tests {
    use super::*;

    #[test]
    fn only_a_gop_or_handed_back_core_is_taken_over() {
        // Observed on GTX 1060: GOP before any load, in-place hand-back, after a cold unload,
        // stuck after an unload that followed a cold reload.
        assert!(core_left_for_takeover(0x0d05_00a9));
        assert!(core_left_for_takeover(0x2d0b_02bb));
        assert!(!core_left_for_takeover(0x4800_0088));
        assert!(!core_left_for_takeover(0xc809_4b88));
        assert!(!core_left_for_takeover(0xc809_4b9b));
        assert!(!core_left_for_takeover(u32::MAX));
        assert!(!core_left_for_takeover(0));
    }

    /// The tests below share `EVO_SLOTS`.
    static SLOTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const BOOT_GPU: u32 = 0x601;
    const COLD_GPU: u32 = 0x602;

    /// The ranges the LS PMU session has to keep clear of.
    #[test]
    fn vram_ranges_follow_the_slot() {
        let _slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        const GPU: u32 = 0x603;
        // SAFETY: `SLOTS` serializes the tests that use `EVO_SLOTS`.
        unsafe {
            assert!(vram_ranges(GPU).iter().all(|r| r.bytes == 0));
            let slot = alloc_slot_for_gpu_mut(GPU).unwrap();
            slot.owner_gpu_id = Some(GPU);
            slot.rt.instmem_phys = 0x1_feb8_0000;
            assert_eq!(
                vram_ranges(GPU).map(|r| (r.base, r.bytes)),
                [(0x1_feb8_0000, EVO_INSTMEM_BYTES), (0, 0)]
            );
            slot.rt.bar1_inst_phys = 0x1_fec0_0000;
            assert_eq!(
                vram_ranges(GPU).map(|r| (r.base, r.bytes)),
                [(0x1_feb8_0000, EVO_INSTMEM_BYTES), (0x1_fec0_0000, EVO_BAR1_TABLES_BYTES)]
            );
            // The PMU session gets both, and refuses a carve over them.
            let mut reserved = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
            assert!(crate::rmapi_node::push_evo_vram_ranges(GPU, &mut reserved.0));
            let carve = |vram: u64| {
                nv_rs_core::gpu::pmu_i2c::CarveLayout::from_vram(
                    Some(vram),
                    vram,
                    &[],
                    reserved.0.as_slice(),
                )
            };
            assert!(carve(0x2_0000_0000).is_some());
            assert!(carve(0x1_ff00_0000).is_none());
            slot.rt.reset();
            slot.owner_gpu_id = None;
        }
    }

    /// A GPU without an EVO runtime gets no slot, so its display allocations stay with the local
    /// allocator, and the BAR1 binding of a GM107's USERD pool is not touched.
    #[test]
    fn only_a_gpu_with_an_evo_runtime_gets_a_slot() {
        let _slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        const GPU: u32 = 0x604;
        for (arch, userd_bar1, evo) in [
            (0x117, false, true),  // GM107 whose USERD pool was refused
            (0x117, true, false),  // GM107
            (0x120, false, true),  // GM200
            (0x126, false, true),  // GM206
            (0x130, true, false),  // GP100
            (0x130, false, false),
            (0x132, false, true),  // GP102
            (0x134, true, true),   // GP104
            (0x137, true, true),   // GP107
            (0x140, false, false), // GV100
            (0x162, false, false), // TU102
        ] {
            assert_eq!(has_evo_runtime(arch, userd_bar1), evo, "{arch:#x} {userd_bar1}");
            if !evo {
                // SAFETY: `SLOTS` serializes the tests that use `EVO_SLOTS`. The token is never
                // used: a refused GPU is left before the first access.
                unsafe {
                    let pci = ptr::dangling_mut::<u32>().cast::<c_void>();
                    configure_pre_gsp_display(
                        GPU, pci, arch << 20 | 0xa1, 0, 0x1_0000_0000, 0x1000_0000, userd_bar1,
                    );
                    assert!(slot_for_gpu_mut(GPU).is_none() && !has_gpu(GPU), "{arch:#x}");
                }
            }
        }
    }

    fn armed() -> GopTakeover {
        GopTakeover {
            heads: 0x1,
            sors: 0x4,
            dp_sors: 0x4,
            fb_end: 0x40_0000,
            dpys: 1 << 3,
            pad: 3,
        }
    }

    /// Claims a free slot for `gpu_id` without hardware (no PCI token: teardown does no MMIO).
    ///
    /// # Safety
    /// Caller holds `SLOTS`.
    unsafe fn claim(gpu_id: u32, gop: Option<GopTakeover>) {
        // SAFETY: the caller holds `SLOTS`, so nothing else reaches `EVO_SLOTS` meanwhile.
        unsafe {
            let slot = alloc_slot_for_gpu_mut(gpu_id).expect("free EVO slot");
            slot.rt.reset();
            slot.owner_gpu_id = Some(gpu_id);
            slot.rt.pascal = true;
            slot.rt.gpu_id = gpu_id;
            slot.rt.set_gop_takeover(gop);
        }
    }

    #[test]
    fn frees_fail_until_a_quarantined_channel_has_stopped() {
        const GPU: u32 = 0x603;
        const CLIENT: u32 = 0xc1d0_0603;
        const CORE: u32 = 0x100;
        const DEVICE: u32 = 0x1;
        let _slots = SLOTS.lock().unwrap();
        let result = |owned, failed| EvoFreeResult { owned, failed };
        // SAFETY: `_slots` keeps the other tests away from `EVO_SLOTS` and `EVO_DISP_OBJS`. The slots
        // have no PCI token, so nothing here does MMIO.
        unsafe {
            claim(GPU, None);
            let slot = slot_for_gpu_mut(GPU).expect("slot");
            slot.rt.channels[0].in_use = true;
            slot.rt.channels[0].h_client = CLIENT;
            slot.rt.channels[0].h_channel = CORE;
            // What `unregister_slot` leaves of a GPU whose channels did not stop.
            slot.rt.active = false;
            slot.quiesce_pending = true;

            assert_eq!(free_object(CLIENT, CORE), result(true, true));
            assert_eq!(free_client(CLIENT), result(true, true));
            // A retry changes nothing, and the record is still there for the next teardown.
            assert_eq!(free_client(CLIENT), result(true, true));
            assert!(slot_for_gpu_mut(GPU).expect("slot").rt.has_any_channel());
            // Neither does another teardown without a device to confirm the stop with.
            unregister_pre_gsp_display(GPU);
            unregister_pre_gsp_display(GPU);
            assert!(retry_retained_pci_lease(GPU));
            assert_eq!(free_client(CLIENT), result(true, true));
            // Other clients, and objects the display does not know, are not held back.
            assert_eq!(free_client(CLIENT + 1), result(false, false));
            assert_eq!(free_object(CLIENT, DEVICE), result(false, false));

            // The channels have stopped.
            let slot = slot_for_gpu_mut(GPU).expect("slot");
            slot.rt.reset();
            slot.quiesce_pending = false;
            assert_eq!(free_client(CLIENT), result(false, false));
            unregister_pre_gsp_display(GPU);
            assert!(slot_for_gpu_mut(GPU).is_none());
        }
    }

    #[test]
    fn gop_takeover_queries_follow_the_gpu_that_owns_it() {
        let _slots = SLOTS.lock().unwrap();
        // SAFETY: `_slots` keeps the other tests away from `EVO_SLOTS` and `EVO_DISP_OBJS`. The slots
        // have no PCI token, so nothing here does MMIO.
        unsafe {
            claim(BOOT_GPU, Some(armed()));
            claim(COLD_GPU, None);

            assert_eq!(pascal_gop_heads(BOOT_GPU), 0x1);
            assert_eq!(pascal_gop_dpys(BOOT_GPU), 1 << 3);
            assert_eq!(pascal_gop_fb_reserve(BOOT_GPU), 0x40_0000);

            // The cold card sees nothing of the boot display's takeover.
            assert_eq!(pascal_gop_heads(COLD_GPU), 0);
            assert_eq!(pascal_gop_dpys(COLD_GPU), 0);
            assert_eq!(pascal_gop_fb_reserve(COLD_GPU), 0);
            let cold = slot_for_gpu_mut(COLD_GPU).expect("cold slot");
            assert!(!cold.rt.gop_core_in_place);
            assert_eq!(pascal_gop_dp_outputs(&cold.rt, &cold.topo), 0);
            assert!(pascal_sor_power_up(ptr::null_mut(), &cold.rt, 1));
            // A GPU without a display slot has no takeover either.
            assert_eq!(pascal_gop_heads(0x6ff), 0);
            assert_eq!(pascal_gop_fb_reserve(0x6ff), 0);

            // Neither does the boot display once its GOP Core is freed and allocated again.
            let boot = slot_for_gpu_mut(BOOT_GPU).expect("boot slot");
            (boot.topo.gop_dp_mask, boot.topo.gop_sor_mask) = (1 << 3, 0x4);
            boot.end_gop_takeover();
            assert!(!boot.rt.gop_core_in_place);
            assert_eq!((boot.topo.gop_dp_mask, boot.topo.gop_sor_mask), (0, 0));
            assert_eq!(pascal_gop_heads(BOOT_GPU) | pascal_gop_dpys(BOOT_GPU), 0);
            boot.rt.set_gop_takeover(Some(armed()));

            // Retiring the boot display's slot drops its record; nothing is left behind.
            unregister_pre_gsp_display(BOOT_GPU);
            assert!(slot_for_gpu_mut(BOOT_GPU).is_none());
            assert_eq!(pascal_gop_heads(BOOT_GPU), 0);
            assert_eq!(pascal_gop_dpys(BOOT_GPU), 0);
            assert_eq!(pascal_gop_fb_reserve(BOOT_GPU), 0);

            // A new GPU taking the freed slot starts without a takeover.
            claim(BOOT_GPU, None);
            assert_eq!(pascal_gop_heads(BOOT_GPU), 0);
            assert_eq!(pascal_gop_fb_reserve(BOOT_GPU), 0);

            unregister_pre_gsp_display(BOOT_GPU);
            unregister_pre_gsp_display(COLD_GPU);
            assert!(slot_for_gpu_mut(COLD_GPU).is_none());
        }
    }
}
