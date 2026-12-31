extern crate std;
use super::*;
use crate::gpu::gr_load_sequence::tests::{hex, non_ctx_load, words};
use std::{format, string::String, vec::Vec};

fn oracle() -> String {
    std::fs::read_to_string(
        std::env::var_os("NV_RS_GRAPHICS_INIT_ORACLE").expect("generate the oracle first"),
    )
    .unwrap()
}

/// Replays the events of one oracle row.
struct Replay<'a> {
    tokens: Vec<&'a str>,
    at: usize,
    line: usize,
}

impl Replay<'_> {
    fn next(&mut self, kind: &str) -> Vec<u64> {
        let token = *self
            .tokens
            .get(self.at)
            .unwrap_or_else(|| panic!("row {}: {kind} after the last original event", self.line));
        let (found, rest) = token.split_once(':').unwrap();
        assert_eq!(found, kind, "row {} event {}: {token}", self.line, self.at);
        self.at += 1;
        rest.split(':').map(hex).collect()
    }
}

impl Io for Replay<'_> {
    type Unavailable = ();
    fn read(&mut self, offset: u32) -> Result<u32, ()> {
        let fields = self.next("r");
        assert_eq!(fields[0], u64::from(offset), "row {}", self.line);
        Ok(fields[1] as u32)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        let fields = self.next("w");
        assert_eq!(
            (fields[0], fields[1]),
            (u64::from(offset), u64::from(value))
        );
        Ok(())
    }
    fn fuse_query(&mut self, id: u32) -> Result<Result<u32, NvStatus>, ()> {
        let fields = self.next("fq");
        assert_eq!(fields[0], u64::from(id), "row {}", self.line);
        Ok(if fields[1] == 0 {
            Ok(fields[2] as u32)
        } else {
            Err(NvStatus(fields[1] as u32))
        })
    }
    fn fuse_read(&mut self, offset: u32) -> Result<u32, ()> {
        let fields = self.next("fr");
        assert_eq!(fields[0], u64::from(offset), "row {}", self.line);
        Ok(fields[1] as u32)
    }
}

fn records_text(geometry: &Geometry) -> String {
    geometry.records[..geometry.gpc_count as usize]
        .iter()
        .map(|record| {
            format!(
                "{:x}:{:x}:{:x}:{:x}:1:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}",
                record.gpc.tpc_count,
                record.gpc.word_4,
                record.gpc.ppc_count,
                record.ppc_present,
                record.tpc_mask,
                record.gpc.graphics_tpc_count,
                record.ppc_tpcs[0],
                record.ppc_tpcs[1],
                record.ppc_tpcs[2],
                record.ppc_masks[0],
                record.ppc_masks[1],
                record.ppc_masks[2]
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
#[ignore = "requires the hash-pinned original Graphics init oracle"]
fn compare_original_graphics_init() {
    let oracle = oracle();
    let (mut built, mut failed, mut refused, mut bus_rows, mut sm_id) = (0usize, 0, 0, 0, 0);
    for (number, line) in oracle.lines().enumerate() {
        let fields: Vec<&str> = line.split(';').collect();
        match fields[0] {
            "K" => {
                assert_eq!(
                    words(fields[1]),
                    [
                        u64::from(GV100.gpcs),
                        u64::from(GV100.grinfo_55c),
                        u64::from(GV100.tpcs_per_gpc),
                        u64::from(GV100.ppcs_per_gpc),
                        3,
                        u64::from(GV100.tile_capacity >> 5)
                    ]
                );
                let primes: Vec<u64> = PRIMES.iter().map(|&prime| u64::from(prime)).collect();
                assert_eq!(words(fields[2]), primes);
            }
            "B" => {
                let mut io = Replay {
                    tokens: fields[2].split_whitespace().collect(),
                    at: 0,
                    line: number + 1,
                };
                let bus = bus_geometry(&mut io).unwrap();
                assert_eq!(io.at, io.tokens.len());
                assert_eq!(
                    words(fields[1]),
                    [
                        u64::from(bus.gpc_count),
                        u64::from(bus.fuse_gpc_count),
                        u64::from(bus.tpcs_per_gpc),
                        u64::from(bus.tpc_total),
                        1,
                        u64::from(bus.bus_664)
                    ],
                    "row {}",
                    number + 1
                );
                bus_rows += 1;
            }
            "N" | "V" => {
                let record = words(fields[1]);
                let bus = Bus {
                    gpc_count: record[0] as u32,
                    fuse_gpc_count: record[1] as u32,
                    tpcs_per_gpc: record[2] as u32,
                    tpc_total: record[3] as u32,
                    bus_664: 0,
                };
                let status = hex(fields[3]) as u32;
                let mut tokens: Vec<&str> = fields[10].split_whitespace().collect();
                // The FIFO registration at the end of _nv033663rm is not part of this module.
                if tokens
                    .last()
                    .is_some_and(|token| token.starts_with("lpwr-166:"))
                {
                    tokens.pop();
                }
                // A failure of the SM-id step ends the events at the 0x40960c read.
                let sm_id_failure = status != 0
                    && tokens
                        .last()
                        .is_some_and(|token| token.starts_with("r:40960c:"));
                let mut io = Replay {
                    tokens,
                    at: 0,
                    line: number + 1,
                };
                match init_locked(&mut io, &bus, &GV100) {
                    Ok(Outcome::Built(geometry)) => {
                        assert_eq!(status, 0, "row {}", number + 1);
                        assert_eq!(io.at, io.tokens.len(), "row {}: events left", number + 1);
                        assert_eq!(records_text(&geometry), fields[4], "row {}", number + 1);
                        let grinfo = words(fields[5]);
                        assert_eq!(
                            [
                                geometry.grinfo_544,
                                geometry.grinfo_548,
                                geometry.grinfo_54c,
                                geometry.grinfo_550,
                                geometry.grinfo_554,
                                geometry.grinfo_558,
                                geometry.grinfo_55c,
                                geometry.grinfo_560
                            ]
                            .map(u64::from),
                            grinfo[..8],
                            "row {}",
                            number + 1
                        );
                        assert_eq!(
                            (grinfo[9], grinfo[10], grinfo[11]),
                            (3, TILE_CAPACITY as u64, 0)
                        );
                        let map: String = geometry
                            .tile_map
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        assert_eq!(map, fields[6], "row {}", number + 1);
                        // Graphics+160c, +15a2, +15c9 set; +15ca, +15e5, +18d4, +50 clear.
                        assert_eq!(
                            words(fields[7]),
                            [
                                1,
                                1,
                                1,
                                0,
                                0,
                                0,
                                0,
                                u64::from(GV100.base_38),
                                u64::from(GV100.gr_188c)
                            ],
                            "row {}",
                            number + 1
                        );
                        let manager: Vec<u64> = GV100
                            .grmgr_28b
                            .iter()
                            .map(|&byte| u64::from(byte))
                            .chain([u64::from(GV100.lpwr_272)])
                            .collect();
                        assert_eq!(words(fields[8]), manager, "row {}", number + 1);
                        let table: Vec<String> = geometry.sm_tpcs[..geometry.grinfo_550 as usize]
                            .iter()
                            .map(|entry| {
                                format!(
                                    "{:x}:{:x}:{:x}",
                                    entry.gpc, entry.tpc, entry.physical as i32 as u32
                                )
                            })
                            .collect();
                        assert_eq!(table.join(","), fields[9], "row {}", number + 1);
                        built += 1;
                    }
                    Ok(Outcome::Failed(found)) => {
                        assert_eq!(found.0, status, "row {}", number + 1);
                        assert_eq!(io.at, io.tokens.len(), "row {}: events left", number + 1);
                        failed += 1;
                        sm_id += usize::from(sm_id_failure);
                    }
                    Err(Error::Unsupported(text)) => {
                        // A GPC without TPCs: the original fails in the SM-id
                        // step, faults, or (every count and second count zero) succeeds.
                        assert_eq!(text, "a GPC without TPCs", "row {}", number + 1);
                        assert!(status == 0xffff || status == 0, "row {}", number + 1);
                        refused += 1;
                    }
                    Err(Error::Unavailable(())) => unreachable!(),
                }
            }
            other => panic!("row kind {other}"),
        }
    }
    assert!(
        built >= 200 && failed >= 40 && refused >= 10 && bus_rows == 24 && sm_id >= 5,
        "{built} {failed} {refused} {bus_rows} {sm_id}"
    );
}

/// Register and fuse words of the traced V100.
struct V100;

impl Io for V100 {
    type Unavailable = ();
    fn read(&mut self, offset: u32) -> Result<u32, ()> {
        Ok(match offset {
            0x200 => 0x1fec_dff1,
            // Transcript lines 37599-37603.
            0x120070 => 0x10_0001,
            0x120078 | 0x22430 => 6,
            0x22438 => 8,
            0x22434 => 7,
            // Not in the transcript (lost events); both fields are forced by
            // the +914 and +910 words the load writes (lines 157093-157110).
            0x502608 | 0x50a608 | 0x512608 | 0x522608 => 0x40007,
            0x51a608 | 0x52a608 => 0x40006,
            // Transcript lines 166336-166353 (KernelGraphics PostLoad reads them again).
            0x500c30 | 0x508c30 | 0x510c30 | 0x520c30 => 0x49,
            0x518c30 | 0x528c30 => 9,
            0x500c34 | 0x508c34 | 0x510c34 | 0x518c34 | 0x520c34 | 0x528c34 => 0x12,
            0x500c38 | 0x508c38 | 0x510c38 | 0x518c38 | 0x520c38 | 0x528c38 => 0x24,
            0x1070 | 0x40960c | 0x500920 => 0,
            other => panic!("unexpected read of {other:#x}"),
        })
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), ()> {
        assert_eq!((offset, value), (0x400100, 0xffff_ffff));
        Ok(())
    }
    fn fuse_query(&mut self, id: u32) -> Result<Result<u32, NvStatus>, ()> {
        assert_eq!(id, FUSE_GPC_MASK);
        Ok(Ok(0))
    }
    fn fuse_read(&mut self, offset: u32) -> Result<u32, ()> {
        // Transcript lines 166291-166335: registers 0x21c38 + 4 * gpc.
        Ok(u32::from(offset == 0xc44 || offset == 0xc4c))
    }
}

fn v100() -> Prepared {
    let bus = bus_geometry(&mut V100).unwrap();
    assert_eq!(
        bus,
        Bus {
            gpc_count: 6,
            fuse_gpc_count: 6,
            tpcs_per_gpc: 7,
            tpc_total: 42,
            bus_664: 8
        }
    );
    match init_locked(&mut V100, &bus, &GV100).unwrap() {
        Outcome::Built(geometry) => Prepared::new(geometry),
        Outcome::Failed(status) => panic!("{status:?}"),
    }
}

#[test]
fn the_traced_v100_words_give_its_geometry() {
    let prepared = v100();
    let geometry = &prepared.geometry;
    let tpcs: Vec<u32> = geometry
        .records
        .iter()
        .map(|record| record.gpc.tpc_count)
        .collect();
    assert_eq!(tpcs, [7, 7, 7, 6, 7, 6]);
    let masks: Vec<u32> = geometry
        .records
        .iter()
        .map(|record| record.tpc_mask)
        .collect();
    // The masks CUDA reads back from the original (GR_GET_TPC_MASK).
    assert_eq!(masks, [0x7f, 0x7f, 0x7f, 0x7e, 0x7f, 0x7e]);
    assert_eq!(
        (
            geometry.grinfo_544,
            geometry.grinfo_548,
            geometry.grinfo_54c,
            geometry.grinfo_554,
            geometry.grinfo_55c
        ),
        (3, 6, 0x3f, 0x28, 4)
    );
    assert_eq!(
        geometry.tile_map[..40],
        [
            0, 1, 2, 4, 3, 5, 0, 1, 2, 4, 3, 5, 0, 1, 2, 4, 3, 5, 0, 1, 2, 4, 3, 5, 0, 1, 2, 4, 5,
            0, 1, 2, 4, 3, 0, 1, 2, 4, 3, 5
        ]
    );
    assert!(geometry.tile_map[40..].iter().all(|&byte| byte == 0x1f));
}

#[test]
fn refusals_come_before_any_write() {
    struct NoWrite(u32);
    impl Io for NoWrite {
        type Unavailable = ();
        fn read(&mut self, offset: u32) -> Result<u32, ()> {
            Ok(match offset {
                0x200 => self.0,
                0x502608 => 0x40000,
                _ => 0x40007,
            })
        }
        fn write(&mut self, _offset: u32, _value: u32) -> Result<(), ()> {
            panic!("a refused InitLocked wrote a register")
        }
        fn fuse_query(&mut self, _id: u32) -> Result<Result<u32, NvStatus>, ()> {
            Ok(Ok(0))
        }
        fn fuse_read(&mut self, _offset: u32) -> Result<u32, ()> {
            Ok(0)
        }
    }
    let bus = Bus {
        gpc_count: 6,
        fuse_gpc_count: 6,
        tpcs_per_gpc: 7,
        tpc_total: 42,
        bus_664: 0,
    };
    assert_eq!(
        init_locked(&mut NoWrite(0), &bus, &GV100),
        Err(Error::Unsupported("Graphics held in reset (_nv033468rm)"))
    );
    assert_eq!(
        init_locked(&mut NoWrite(0x1000), &bus, &GV100),
        Err(Error::Unsupported("a GPC without TPCs"))
    );
    for count in [0, 7] {
        let bus = Bus {
            gpc_count: count,
            ..bus
        };
        assert!(init_locked(&mut NoWrite(0x1000), &bus, &GV100).is_err());
    }
}

/// The inputs the existing traced load case uses come out of the producers.
#[test]
#[ignore = "requires the load oracle, the container and the physical transcript"]
fn the_traced_load_runs_on_inputs_produced_here() {
    use crate::gpu::gr_load_sequence::tests as load_tests;
    use crate::gpu::gr_load_sequence::{load, Buffer, Refused};
    let list = non_ctx_load();
    let prepared = v100();
    // Outside the producers: GPU bytes of first open, the two KernelGmmu
    // buffers (transcript lines 156736-156737) and the objects present.
    let buffer = |address| Buffer {
        address,
        target: 0,
        flag: 0,
        size: 0x10000,
    };
    let environment = Environment {
        gpu_911: true,
        gpu_52fc: false,
        gpu_915: true,
        gpu_917: false,
        gpu_918: false,
        gpu_919: false,
        gpu_926: false,
        buffers: [buffer(0x7_fdf8_0000), buffer(0x7_fdf9_0000)],
        mc_present: true,
        lpwr_present: true,
        lpwr_11c0_present: true,
        non_ctx_load: &list,
        refused: Refused::default(),
    };
    let produced = prepared.inputs(&GV100, &environment);
    // Field by field against the state the original preparation left (first S row).
    let oracle = std::fs::read_to_string(
        std::env::var_os("NV_RS_GRAPHICS_LOAD_ORACLE").expect("generate the load oracle first"),
    )
    .unwrap();
    let first = oracle.lines().find(|line| line.starts_with("S;")).unwrap();
    let fields: Vec<&str> = first.split(';').skip(1).collect();
    let row = load_tests::row(&fields);
    let original = load_tests::inputs(&row, &list);
    let total = original.grinfo_554 as usize;
    assert_eq!(produced.gpcs, original.gpcs);
    assert_eq!(produced.tile_map[..total], original.tile_map[..total]);
    assert_eq!(produced.buffers, original.buffers);
    assert_eq!(produced.refused, original.refused);
    let scalars = |inputs: &Inputs<'_>| {
        (
            (
                inputs.gpu_911,
                inputs.gpu_52fc,
                inputs.gpu_917,
                inputs.gpu_918,
            ),
            (
                inputs.gpu_919,
                inputs.gpu_926,
                inputs.three_d,
                inputs.gr_15a2,
                inputs.gr_50,
            ),
            (
                inputs.base_38,
                inputs.gr_188c,
                inputs.grinfo_528,
                inputs.grinfo_544,
            ),
            (
                inputs.grinfo_548,
                inputs.grinfo_554,
                inputs.grinfo_55c,
                inputs.tile_words,
            ),
            (
                inputs.grmgr_28b,
                inputs.mc_present,
                inputs.lpwr_present,
                inputs.lpwr_272,
            ),
        )
    };
    assert_eq!(scalars(&produced), scalars(&original));
    assert_eq!(produced.gpu_915, original.gpu_915);
    // And the load on these inputs reproduces the transcript.
    let transcript = std::fs::read_to_string(
        std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("path of b3-bar0.txt"),
    )
    .unwrap();
    let lines: Vec<&str> = transcript
        .lines()
        .skip(load_tests::FIRST_LINE - 1)
        .take(load_tests::LAST_LINE - load_tests::FIRST_LINE + 1)
        .collect();
    let mut io = load_tests::Physical { lines, at: 0 };
    let loaded = load(&mut io, &produced, 0, false).unwrap().unwrap();
    assert_eq!(io.at, io.lines.len());
    assert_eq!(loaded.status, NvStatus::OK);
}

#[test]
fn the_traced_v100_gets_its_sm_ids() {
    let prepared = v100();
    let geometry = &prepared.geometry;
    assert_eq!(geometry.grinfo_550, 40);
    let mut seen = [0u32; MAX_GPCS];
    for entry in &geometry.sm_tpcs[..40] {
        let gpc = usize::from(entry.gpc);
        assert_eq!(seen[gpc] >> entry.tpc & 1, 0, "a TPC is listed once");
        seen[gpc] |= 1 << entry.tpc;
        assert!(entry.physical >= 0);
    }
    // Every TPC of the PPC words is listed: 7, 7, 7, 6, 7, 6.
    assert_eq!(seen, [0x7f, 0x7f, 0x7f, 0x3f, 0x7f, 0x3f]);
    assert_eq!(geometry.sm_tpcs[40], SmTpc::default());
    // In place on dirty storage: the same result.
    let mut again = prepared;
    again.geometry.tile_map[0] = 0xee;
    again.geometry.sm_tpcs[41].gpc = 5;
    assert_eq!(
        again.init_locked(&mut V100, &bus_geometry(&mut V100).unwrap(), &GV100),
        Ok(Ok(()))
    );
    assert_eq!(again, prepared);
    assert_eq!(again.gpcs().len(), 6);
}

/// The providers of the bring-up level (kernel/gr_bringup.rs composes the
/// same core functions) over the physical transcript: no line of the traced
/// load is left to a placeholder.
mod level {
    use super::*;
    use crate::gpu::{
        clock_gating, clock_gating_providers as providers, gr_level,
        gr_load_sequence::{self as load, tests::Physical},
        gr_unload, gr_zbc,
        memsys_zbc::{self, Tables},
        registers::RegisterIo,
    };
    use crate::mmu::engine_discovery::EngineRecord;

    struct Quiet;
    impl providers::Diagnostics for Quiet {
        fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus> {
            panic!("diagnostic {module:x} {location:x}")
        }
        fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
            panic!("assertion {line:x}")
        }
        fn assert_status(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
            panic!("assertion {status:?} {line:x}")
        }
    }
    impl providers::Registry for Quiet {
        fn registry_dword(&mut self, _key: &'static str) -> Result<Option<u32>, NvStatus> {
            Ok(None)
        }
    }

    /// Register access of the level: the transcript, or a recorded model.
    trait Bus {
        fn bus_read(&mut self, offset: u32) -> u32;
        fn bus_write(&mut self, offset: u32, value: u32);
        fn delay(&mut self, microseconds: u32);
    }
    impl Bus for Physical<'_> {
        fn bus_read(&mut self, offset: u32) -> u32 {
            load::Io::read(self, offset).unwrap()
        }
        fn bus_write(&mut self, offset: u32, value: u32) {
            load::Io::write(self, offset, value).unwrap()
        }
        fn delay(&mut self, _microseconds: u32) {
            panic!("the traced load has no delay")
        }
    }
    #[derive(Default)]
    struct Model(Vec<String>);
    impl Bus for Model {
        fn bus_read(&mut self, offset: u32) -> u32 {
            self.0.push(format!("r:{offset:x}"));
            match offset {
                0x200 => 0x1fec_dff1,
                0x12006c => 0x10,
                _ => 0,
            }
        }
        fn bus_write(&mut self, offset: u32, value: u32) {
            self.0.push(format!("w:{offset:x}:{value:x}"));
        }
        fn delay(&mut self, microseconds: u32) {
            self.0.push(format!("du:{microseconds}"));
        }
    }

    struct Level<B: Bus> {
        bus: B,
        records: Vec<EngineRecord>,
        words: providers::FeatureWords,
        record: providers::FeatureRecord,
        vbios: load::Overrides,
        queries: usize,
        gating: usize,
        /// The source lines of the timeout checks, when waiting is expected.
        polls: Option<Vec<u32>>,
    }

    impl<B: Bus> RegisterIo for Level<B> {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.bus.bus_read(offset))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.bus.bus_write(offset, value);
            Ok(())
        }
    }
    impl<B: Bus> gr_level::FalconIo for Level<B> {
        fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
            self.bus.delay(microseconds);
            Ok(())
        }
    }
    impl<B: Bus> load::Io for Level<B> {
        type Unavailable = NvStatus;
        fn read(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.read32(offset)
        }
        fn write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.write32(offset, value)
        }
        fn timeout_start(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn timeout_check(&mut self, line: u32) -> Result<NvStatus, NvStatus> {
            self.polls.as_mut().expect("nothing waits").push(line);
            Ok(NvStatus::OK)
        }
        fn yield_now(&mut self) -> Result<(), NvStatus> {
            assert!(self.polls.is_some(), "nothing waits");
            Ok(())
        }
        fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, NvStatus> {
            self.queries += 1;
            let records = self.records.clone();
            gr_level::engine_busy(self, &records, 0xd334_df00)
        }
        fn idle_wait_trace(&mut self) -> Result<(), NvStatus> {
            panic!("nothing waits")
        }
        fn idle_timeout_dump(&mut self) -> Result<(), NvStatus> {
            panic!("nothing waits")
        }
        fn vbios_overrides(&mut self) -> Result<Result<load::Overrides, NvStatus>, NvStatus> {
            Ok(Ok(self.vbios))
        }
        fn zbc_tables(&mut self, _argument: u32) -> Result<(), NvStatus> {
            panic!("gr_zbc::load answers it")
        }
        fn lpwr_feature_supported(&mut self) -> Result<bool, NvStatus> {
            Ok(gr_level::lpwr_feature_supported(
                gr_level::pg_controls(true, false).unwrap(),
                gr_level::PG_CONTROL_0_FEATURES,
                0,
                2,
            ))
        }
    }
    impl<B: Bus> load::LoadIo for Level<B> {
        fn report_init_error(&mut self, status: NvStatus) -> Result<(), NvStatus> {
            panic!("{status:?}")
        }
        fn fecs_027641(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn gpccs_method_80(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn clock_gating_033505(&mut self) -> Result<(), NvStatus> {
            self.gating += 1;
            let inputs = clock_gating::Inputs {
                gpu_22c8: Some(providers::GV100_OBJECT_22C8),
                gpu_6d41: false,
            };
            let graphics = clock_gating::GraphicsInputs {
                gr_160c: true,
                gr_1596: false,
            };
            clock_gating::graphics_clock_gating(self, inputs, graphics).map(|_| ())
        }
    }
    impl<B: Bus> gr_unload::UnloadIo for Level<B> {
        fn fecs_027643(&mut self, _flags: u32) -> Result<NvStatus, NvStatus> {
            gr_level::falcon_unload(self, gr_level::FECS_BASE)
        }
        fn gpccs_method_88(&mut self, _flags: u32) -> Result<NvStatus, NvStatus> {
            gr_level::falcon_unload(self, gr_level::GPCCS_BASE)
        }
        fn fecs_context_unload_033702(&mut self) -> Result<(), NvStatus> {
            panic!("flags are zero")
        }
    }
    impl<B: Bus> clock_gating::Services for Level<B> {
        fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
            providers::feature_state(
                &mut Quiet,
                &self.words,
                &mut self.record,
                feature,
                descriptor,
            )
        }
        fn record_feature(
            &mut self,
            feature: u32,
            descriptor: u32,
            flag: bool,
        ) -> Result<(), NvStatus> {
            providers::record_feature(&mut Quiet, &mut self.record, feature, descriptor, flag)
        }
        fn graphics_select(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn graphics_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.write32(offset, value)
        }
        fn nv042890(&mut self) -> Result<bool, NvStatus> {
            panic!("not reached on a GV100")
        }
        fn nv042924(&mut self) -> Result<(), NvStatus> {
            panic!("not reached on a GV100")
        }
        fn nv042925(&mut self) -> Result<(), NvStatus> {
            panic!("not reached on a GV100")
        }
        fn child_slot_118(&mut self, _flag: bool) -> Result<(), NvStatus> {
            panic!("not reached on a GV100")
        }
        fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
            panic!("not reached on a GV100")
        }
        fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
            Ok(6)
        }
        fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
            panic!("not reached on a GV100")
        }
    }

    fn level<B: Bus>(bus: B) -> Level<B> {
        // The engine table and the VBIOS table of the traced V100 from the
        // level oracle (rows T and VP).
        let oracle = std::fs::read_to_string(
            std::env::var_os("NV_RS_GRAPHICS_LEVEL_ORACLE").expect("generate the level oracle"),
        )
        .unwrap();
        let field = |kind: &str, index: usize| -> String {
            let line = oracle.lines().find(|line| line.starts_with(kind)).unwrap();
            line.split(';').nth(index).unwrap().into()
        };
        let table = field("T;", 2);
        let records = table
            .as_bytes()
            .chunks(200)
            .map(|record| {
                let bytes: Vec<u8> = record
                    .chunks(2)
                    .map(|pair| hex(core::str::from_utf8(pair).unwrap()) as u8)
                    .collect();
                EngineRecord::from_bytes(&bytes).unwrap()
            })
            .collect();
        assert_eq!(
            hex(&field("VP;", 5)),
            0,
            "_nv000194rm status on the V100 image"
        );
        Level {
            bus,
            records,
            words: providers::read_registry_overrides(&mut Quiet, false, false)
                .unwrap()
                .words,
            record: providers::FeatureRecord::default(),
            vbios: load::Overrides {
                version: hex(&field("VP;", 6)) as u32,
                count: hex(&field("VP;", 7)) as u32,
            },
            queries: 0,
            gating: 0,
            polls: None,
        }
    }

    /// The transcript with answers the traced run did not see: the first
    /// `left` reads of `register` return `value`; with `extra` they are reads
    /// the transcript does not hold, otherwise they replace its value.
    struct Injected<'a> {
        physical: Physical<'a>,
        register: u32,
        value: u32,
        left: u32,
        extra: bool,
        reads: usize,
        writes: usize,
    }
    impl Bus for Injected<'_> {
        fn bus_read(&mut self, offset: u32) -> u32 {
            self.reads += 1;
            if offset == self.register && self.left != 0 {
                self.left -= 1;
                if !self.extra {
                    self.physical.bus_read(offset);
                }
                return self.value;
            }
            // What the idle wait reads only after bit 31 of 0x409b00.
            if offset == 0x40060c {
                return 0;
            }
            self.physical.bus_read(offset)
        }
        fn bus_write(&mut self, offset: u32, value: u32) {
            self.writes += 1;
            self.physical.bus_write(offset, value)
        }
        fn delay(&mut self, _microseconds: u32) {
            panic!("the traced load has no delay")
        }
    }

    fn environment(list: &[u8]) -> Environment<'_> {
        let buffer = |address| load::Buffer {
            address,
            target: 0,
            flag: 0,
            size: 0x10000,
        };
        Environment {
            gpu_911: true,
            gpu_52fc: false,
            gpu_915: true,
            gpu_917: false,
            gpu_918: false,
            gpu_919: false,
            gpu_926: false,
            buffers: [buffer(0x7_fdf8_0000), buffer(0x7_fdf9_0000)],
            mc_present: true,
            lpwr_present: true,
            lpwr_11c0_present: true,
            non_ctx_load: list,
            refused: load::Refused {
                gpu_22e8_present: gr_level::pmgr_051499_acts(true, gr_level::GV100_PMGR_2C8),
                ..load::Refused::default()
            },
        }
    }

    const ZBC: gr_zbc::Zbc = gr_zbc::Zbc {
        disable_default_load: false,
        supported: true,
        rc_164: 0,
        rc_168: 0,
        refused: memsys_zbc::Refused {
            restore: false,
            memsys_1339: false,
            memsys_8cd0: false,
            gr_1591: false,
            mig_in_use: false,
        },
    };

    #[test]
    #[ignore = "requires the level oracle, the container and the physical transcript"]
    fn the_level_providers_reproduce_every_line_of_the_traced_load() {
        use crate::gpu::gr_load_sequence::tests::{FIRST_LINE, LAST_LINE};
        let list = non_ctx_load();
        let prepared = v100();
        let environment = environment(&list);
        let inputs = prepared.inputs(&GV100, &environment);
        let mut tables = Tables::allocated();
        assert_eq!(load::refusal(&inputs), None);
        assert_eq!(memsys_zbc::refusal(&ZBC.config(&inputs), &tables, 0), None);
        let transcript = std::fs::read_to_string(
            std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("path of b3-bar0.txt"),
        )
        .unwrap();
        let lines: Vec<&str> = transcript
            .lines()
            .skip(FIRST_LINE - 1)
            .take(LAST_LINE - FIRST_LINE + 1)
            .collect();
        let mut io = level(Physical { lines, at: 0 });
        assert_eq!(
            io.vbios,
            load::Overrides {
                version: 0x20,
                count: 0
            }
        );
        let completed = gr_zbc::load(&mut io, &inputs, &ZBC, &mut tables, 0, false)
            .unwrap()
            .unwrap();
        // All 1,629 lines, in order, by the level's own providers.
        assert_eq!(io.bus.at, LAST_LINE - FIRST_LINE + 1);
        assert_eq!((io.queries, io.gating), (7, 1));
        assert_eq!(completed.loaded.status, NvStatus::OK);
        assert_eq!(completed.zbc_status, Some(NvStatus::OK));
        assert!(completed.loaded.gr_1591 && completed.loaded.gr_1620);
        assert_eq!(completed.loaded.outputs.grinfo_608, 0x40);
        let features: Vec<(bool, bool, bool)> = completed
            .loaded
            .outputs
            .features
            .iter()
            .map(|feature| (feature.wanted, feature.done, feature.allowed))
            .collect();
        assert_eq!(features[..4], [(true, true, true); 4]);
        assert_eq!(features[4], (false, false, false));
    }

    /// Bring-up level 7 made 350 register reads in the load on the V100
    /// (twice) where the transcript has 349, with 1,280 writes, seven status
    /// queries, status 0 and every feature done. Exactly two answers the
    /// traced run did not see give those numbers: a TPC poll of the three
    /// feature steps that is not yet clear at its first read (the original
    /// repeats the read after a timeout check and a yield), or bit 31 of
    /// 0x409b00 in one idle wait (one read of 0x40060c). The level's note
    /// 47520023 tells them apart: only the first makes a timeout check.
    #[test]
    #[ignore = "requires the level oracle, the container and the physical transcript"]
    fn one_unanswered_poll_is_one_more_read_and_nothing_else() {
        use crate::gpu::gr_load_sequence::tests::{FIRST_LINE, LAST_LINE};
        let list = non_ctx_load();
        let prepared = v100();
        let environment = environment(&list);
        let inputs = prepared.inputs(&GV100, &environment);
        let transcript = std::fs::read_to_string(
            std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("path of b3-bar0.txt"),
        )
        .unwrap();
        // (register, value, a read the transcript lacks, timeout check lines)
        let cases: [(u32, u32, bool, &[u32]); 4] = [
            (0x504354, 0xff, true, &[0x773]),
            (0x504368, 3, true, &[0x82f]),
            (0x504620, 3, true, &[0x861]),
            (0x409b00, 0x8000_0000, false, &[]),
        ];
        for (register, value, extra, lines) in cases {
            let physical = Physical {
                lines: transcript
                    .lines()
                    .skip(FIRST_LINE - 1)
                    .take(LAST_LINE - FIRST_LINE + 1)
                    .collect(),
                at: 0,
            };
            let mut io = level(Injected {
                physical,
                register,
                value,
                left: 1,
                extra,
                reads: 0,
                writes: 0,
            });
            io.polls = Some(Vec::new());
            let mut tables = Tables::allocated();
            let completed = gr_zbc::load(&mut io, &inputs, &ZBC, &mut tables, 0, false)
                .unwrap()
                .unwrap();
            assert_eq!(io.bus.physical.at, LAST_LINE - FIRST_LINE + 1);
            assert_eq!((io.bus.reads, io.bus.writes), (350, 1280), "{register:x}");
            assert_eq!((io.queries, io.gating), (7, 1));
            assert_eq!(io.polls.as_deref(), Some(lines), "{register:x}");
            assert_eq!(completed.loaded.status, NvStatus::OK);
            assert_eq!(completed.zbc_status, Some(NvStatus::OK));
            assert!(completed
                .loaded
                .outputs
                .features
                .iter()
                .take(4)
                .all(|feature| feature.wanted && feature.done && feature.allowed));
        }
    }

    #[test]
    #[ignore = "requires the level oracle"]
    fn the_level_unload_is_the_emulated_sequence() {
        let prepared = v100();
        let mut io = level(Model::default());
        let unloaded = gr_unload::unload(
            &mut io,
            &gr_unload::Inputs {
                gpcs: prepared.gpcs(),
                three_d: true,
                gr_188c: GV100.gr_188c,
                gr_1620: true,
                gpu_91d: false,
                idle: load::Idle {
                    gr_50: false,
                    gpu_915: true,
                    gpu_917: false,
                    gpu_918: false,
                    gpu_919: false,
                    gpu_926: false,
                },
                refused: gr_unload::Refused::default(),
            },
            0,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(unloaded.status, NvStatus::OK);
        assert!(unloaded.gr_1591_cleared && !unloaded.gr_1620);
        let events = &io.bus.0;
        let (reads, writes) = (
            events
                .iter()
                .filter(|event| event.starts_with("r:"))
                .count(),
            events
                .iter()
                .filter(|event| event.starts_with("w:"))
                .count(),
        );
        // Idle wait (5 reads), 0x400500, 80 TPC and 12 GPC writes, the LTC
        // count and 32 LTC writes, 8 enable writes, two Falcons.
        assert_eq!((reads, writes), (8, 135));
        assert_eq!(
            events[..6],
            [
                "r:400700",
                "r:3080",
                "r:2640",
                "r:409b00",
                "r:200",
                "w:400500:0"
            ]
        );
        assert_eq!(
            events[events.len() - 7..],
            [
                "w:409c24:0",
                "r:409048",
                "du:1",
                "w:409014:ffffffff",
                "r:41a048",
                "du:1",
                "w:41a014:ffffffff"
            ]
        );
        assert!(events.iter().all(|event| !event.ends_with(":ffffffff")
            || event.starts_with("w:409014")
            || event.starts_with("w:41a014")));
    }

    #[test]
    fn compute_tile_map_bounds_output_prefix_and_leaves_noop_maps_unchanged() {
        let mut short = [0x1fu8; 1];
        assert_eq!(compute_tile_map(&[1, 1], 2, &mut short), 1);
        assert_eq!(short, [0]);

        let mut empty = [];
        assert_eq!(compute_tile_map(&[1, 1], 2, &mut empty), 1);

        let mut unchanged = [0x1fu8; 4];
        assert_eq!(compute_tile_map(&[1, 1], 0, &mut unchanged), 1);
        assert_eq!(unchanged, [0x1f; 4]);
        assert_eq!(compute_tile_map(&[0, 0], 2, &mut unchanged), 1);
        assert_eq!(unchanged, [0x1f; 4]);

        // Only the first MAX_GPCS (6) counts are considered; extra entries are ignored.
        let mut capped = [0x1fu8; 6];
        assert_eq!(compute_tile_map(&[1, 1, 1, 1, 1, 1, 9], 6, &mut capped), 5);
        assert!(capped.iter().all(|&gpc| gpc < 6));
    }
}
