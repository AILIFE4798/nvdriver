//! Pascal GOP takeover: a native DP output the VBIOS/UEFI GOP left lit is advertised and
//! reported connected without AUX traffic.

use super::*;

/// Zotac GTX 1070 (GP104) VBIOS display tables: the same DP++ layout as the GTX 1060,
/// output 3 = DP on CCB I2C 8 / AUX 2 with TMDS sibling output 4.
fn zotac_1070_pascal_topology() -> PreGspDisplayTopology {
    extern crate std;
    const SLICE: &[u8] = include_bytes!("../../tests/fixtures/gp104-zotac-1070-dcb.bin");
    const SLICE_OFFSET: usize = 0x4c46;
    const DCB_OFFSET: usize = 0x5446;
    let mut rom = std::vec![0u8; SLICE_OFFSET + SLICE.len()];
    rom[0] = 0x55;
    rom[1] = 0xaa;
    rom[0x36..0x38].copy_from_slice(&(DCB_OFFSET as u16).to_le_bytes());
    rom[SLICE_OFFSET..].copy_from_slice(SLICE);
    let info = crate::gpu::display_outputs::read_prom_dcb_board_info(|addr| {
        let off = (addr - u64::from(crate::gpu::rom::PROM_BASE)) as usize;
        if off + 4 <= rom.len() {
            u32::from_le_bytes([rom[off], rom[off + 1], rom[off + 2], rom[off + 3]])
        } else {
            0
        }
    })
    .expect("GP104 DCB");
    let mut topo = PreGspDisplayTopology::empty();
    topo.board = info;
    topo.finalize_init(0x100, ArchFamily::Pascal, 4);
    assert!(topo.board.outputs.get(3).unwrap().is_dp());
    assert_eq!(topo.board.aux_port_for_output(3), Some(2));
    assert_eq!(topo.board.display_id_for_output(3), Some(DP_DPY));
    assert_eq!(topo.board.display_id_for_output(4), Some(SIBLING_DPY));
    topo
}

/// Display IDs of DP output 3 and its TMDS sibling, output 4.
const DP_DPY: u32 = 1 << 12;
const SIBLING_DPY: u32 = 1 << 13;

#[test]
fn pascal_gop_dp_output_is_advertised_and_connected_without_probe() {
    let mut topo = zotac_1070_pascal_topology();
    let mut tmds_bits = 0u32;
    for i in 0..topo.board.outputs.output_count() {
        if topo.board.outputs.get(i).unwrap().is_tmds() {
            tmds_bits |= topo.board.display_id_for_output(i).unwrap();
        }
    }
    topo.gop_dp_mask = DP_DPY;
    assert_eq!(topo.supported_display_mask(), tmds_bits | DP_DPY);
    // A TMDS bit in the mask adds nothing; it is advertised anyway.
    topo.gop_dp_mask = DP_DPY | tmds_bits;
    assert_eq!(topo.supported_display_mask(), tmds_bits | DP_DPY);
    topo.gop_dp_mask = DP_DPY;
    // No register access at all for the GOP output: every access is a test failure.
    struct NoIo;
    impl RegisterIo for NoIo {
        fn read32(&mut self, addr: u32) -> Result<u32, nv_rs_abi::NvStatus> {
            panic!("unexpected read {addr:#x}")
        }
        fn write32(&mut self, addr: u32, _v: u32) -> Result<(), nv_rs_abi::NvStatus> {
            panic!("unexpected write {addr:#x}")
        }
    }
    let mut delay = |_us: u32| {};
    assert_eq!(
        topo.probe_connect_state(&mut NoIo, &mut delay, DP_DPY),
        DP_DPY
    );
    assert_eq!(topo.connected_mask & DP_DPY, DP_DPY);
    topo.family = ArchFamily::Maxwell2;
    assert_eq!(topo.supported_display_mask(), tmds_bits);
}

/// GTX 1060 (GP106) as boot display: GOP on head 0 / SOR2, pad macro 2, DP output 3, scanout
/// up to 4 MiB.
const ARMED: GopTakeover = GopTakeover {
    heads: 0x1,
    sors: 0x4,
    dp_sors: 0x4,
    fb_end: 0x40_0000,
    dpys: DP_DPY,
    pad: 3,
};

#[test]
fn gop_takeover_is_per_gpu_runtime_state() {
    // One driver instance, two GPUs: a GOP-armed boot display and a cold card.
    let mut boot = EvoRuntimeState::empty();
    let mut cold = EvoRuntimeState::empty();
    boot.set_gop_takeover(Some(ARMED));
    cold.set_gop_takeover(None);

    assert!(boot.gop_core_in_place);
    assert_eq!(boot.gop_takeover(), Some(&ARMED));
    assert_eq!(boot.gop_heads(), 0x1);
    assert_eq!(boot.gop_dpys(), DP_DPY);
    assert_eq!(boot.gop_fb_reserve(), 0x40_0000);
    assert!(boot.gop_owns_sor(2));
    assert!(!boot.gop_owns_sor(0));
    assert!(!boot.gop_owns_sor(40));

    assert!(!cold.gop_core_in_place);
    assert_eq!(cold.gop_takeover(), None);
    assert_eq!(cold.gop_heads(), 0);
    assert_eq!(cold.gop_dpys(), 0);
    assert_eq!(cold.gop_fb_reserve(), 0);
    assert!(!cold.gop_owns_sor(2));
}

#[test]
fn gop_dp_output_needs_a_sor_armed_for_dp() {
    let topo = zotac_1070_pascal_topology();
    let dp = topo.board.outputs.get(3).unwrap();
    let tmds = topo.board.outputs.get(4).unwrap();
    // Output 4 is the TMDS sibling of DP output 3: same SOR.
    assert!(tmds.is_tmds());
    assert_eq!(tmds.entry.or_mask, dp.entry.or_mask);
    let sor_mask = u32::from(dp.entry.or_mask);
    let pad = u32::from(topo.board.aux_port_for_output(3).unwrap()) + 1;
    let dp_armed = GopTakeover {
        sors: sor_mask,
        dp_sors: sor_mask,
        pad,
        ..ARMED
    };
    assert_eq!(topo.gop_dp_outputs(&dp_armed), DP_DPY);
    // The GOP armed that SOR for TMDS (the sibling): no DP output is GOP-lit.
    let tmds_armed = GopTakeover {
        dp_sors: 0,
        ..dp_armed
    };
    assert_eq!(topo.gop_dp_outputs(&tmds_armed), 0);
    // DP on another SOR, or no pad routed: no match either.
    let other_sor = GopTakeover {
        dp_sors: !sor_mask & 0xf,
        ..dp_armed
    };
    assert_eq!(topo.gop_dp_outputs(&other_sor), 0);
    let no_pad = GopTakeover { pad: 0, ..dp_armed };
    assert_eq!(topo.gop_dp_outputs(&no_pad), 0);
}

#[test]
fn dfp_assign_sor_keeps_the_gop_sors() {
    struct NoIo;
    impl RegisterIo for NoIo {
        fn read32(&mut self, addr: u32) -> Result<u32, nv_rs_abi::NvStatus> {
            panic!("unexpected read {addr:#x}")
        }
        fn write32(&mut self, addr: u32, _v: u32) -> Result<(), nv_rs_abi::NvStatus> {
            panic!("unexpected write {addr:#x}")
        }
    }
    let mut delay = |_us: u32| {};
    let mut topo = zotac_1070_pascal_topology();
    assert!(topo.has_sor_crossbar());
    let gop_sors = u32::from(topo.board.outputs.get(3).unwrap().entry.or_mask);
    let mut assign = |topo: &mut PreGspDisplayTopology, dpy: u32| -> Option<u32> {
        let mut p = [0u8; 80];
        idx::put_u32(&mut p, 4, dpy);
        assert_eq!(
            topo.handle_nv0073_ctrl::<NoIo, _>(
                NV0073_CTRL_CMD_DFP_ASSIGN_SOR,
                &mut p,
                None,
                &mut delay
            ),
            Some(NV_OK)
        );
        (0..4u32).find(|&s| idx::u32(&p, 0x28 + s as usize * 8) & dpy != 0)
    };
    // Without a takeover the TMDS sibling gets the SOR its DCB entry names.
    let cold = assign(&mut topo, SIBLING_DPY).expect("SOR");
    assert_ne!(gop_sors & (1 << cold), 0);
    // With the GOP on that SOR, the sibling gets another one; the GOP DP output keeps it.
    topo = zotac_1070_pascal_topology();
    topo.gop_dp_mask = DP_DPY;
    topo.gop_sor_mask = gop_sors;
    let sibling = assign(&mut topo, SIBLING_DPY).expect("SOR");
    assert_eq!(gop_sors & (1 << sibling), 0);
    let gop = assign(&mut topo, DP_DPY).expect("SOR");
    assert_ne!(gop_sors & (1 << gop), 0);
}

#[test]
fn gop_dp_output_keeps_its_state_through_a_sibling_ddc_probe() {
    // Every access fails: the shared port's DDC read of the TMDS sibling finds no sink.
    struct DeadIo;
    impl RegisterIo for DeadIo {
        fn read32(&mut self, _addr: u32) -> Result<u32, nv_rs_abi::NvStatus> {
            Err(nv_rs_abi::NvStatus(0xffff))
        }
        fn write32(&mut self, _addr: u32, _v: u32) -> Result<(), nv_rs_abi::NvStatus> {
            Err(nv_rs_abi::NvStatus(0xffff))
        }
    }
    let mut delay = |_us: u32| {};
    let mut topo = zotac_1070_pascal_topology();
    let port = topo.board.pmgr_i2c_port_for_output(3);
    assert!(port.is_some());
    assert_eq!(topo.board.pmgr_i2c_port_for_output(4), port);
    topo.gop_dp_mask = DP_DPY;
    assert_eq!(
        topo.probe_connect_state(&mut DeadIo, &mut delay, DP_DPY),
        DP_DPY
    );
    // Only the TMDS sibling is probed: it reads disconnected, the GOP DP output stays
    // connected with no EDID.
    assert_eq!(
        topo.probe_connect_state(&mut DeadIo, &mut delay, SIBLING_DPY),
        0
    );
    assert_eq!(topo.connected_mask & (DP_DPY | SIBLING_DPY), DP_DPY);
    assert!(topo.cached_edid(3).is_none());
    // Both at once: the same.
    assert_eq!(
        topo.probe_connect_state(&mut DeadIo, &mut delay, DP_DPY | SIBLING_DPY),
        DP_DPY
    );
    assert_eq!(topo.connected_mask & (DP_DPY | SIBLING_DPY), DP_DPY);
}

#[test]
fn gop_takeover_ends_on_cold_reinit_and_reset() {
    let mut rt = EvoRuntimeState::empty();
    rt.set_gop_takeover(Some(ARMED));
    // A later init of the same GPU that finds its Core cold ends the takeover.
    rt.set_gop_takeover(None);
    assert!(!rt.gop_core_in_place);
    assert_eq!(rt.gop, GopTakeover::empty());
    assert_eq!(rt.gop_heads() | rt.gop_dpys(), 0);
    assert_eq!(rt.gop_fb_reserve(), 0);

    // Teardown (`reset`) drops it too.
    rt.set_gop_takeover(Some(ARMED));
    rt.reset();
    assert!(!rt.gop_core_in_place);
    assert_eq!(rt.gop, GopTakeover::empty());
    assert_eq!(rt.gop_fb_reserve(), 0);

    // A record left behind without the flag is never reported.
    rt.gop = ARMED;
    assert_eq!(rt.gop_takeover(), None);
    assert_eq!(rt.gop_heads() | rt.gop_dpys(), 0);
    assert_eq!(rt.gop_fb_reserve(), 0);
}
