//! Voltage regulators and rails of the two real P100 ROMs, read through the
//! GP100 parsers on the build machine (see `gp100_vbios_rom_tests` for how
//! the ROMs are found; the tests print `skipped: ...` when a ROM is absent).
//! Prints table facts only: types, domains, voltages, GPIO lines, VFE
//! equation shapes and coefficients. No identifiers and no fuse words (the
//! ROM holds only the fuse defaults).
//!
//! The VFE evaluation here is test-only and partly inferred: nvgpu passes
//! the coefficients to the PMU as raw words. Type 1 (quadratic) is read as
//! IEEE single precision because a separate `QUADRATIC_FXP` type exists;
//! fuse values follow nvgpu's `hw_correction_scale` (20.12 fixed, default
//! 1 << 12) and `hw_correction_offset`.

extern crate std;

use super::{
    gp100_perf_tables::{self as perf, Vfe},
    gp100_vbios_tables::{Gp100Rom, Gp100Tables},
    gp100_vfe as vfe, gp100_voltage as volt,
};
use std::{format, string::String, vec::Vec};

fn read_rom(card: &str) -> Option<Vec<u8>> {
    let home = std::env::var_os("HOME").expect("HOME must be set to locate the GP100 ROM fixtures");
    let path = std::path::PathBuf::from(home).join(format!("nvdriver-test/vbios/gp100-{card}.rom"));
    match std::fs::read(&path) {
        Ok(rom) => Some(rom),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => panic!("{card}: read {}: {err}", path.display()),
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn f32_at(bytes: &[u8], at: usize) -> f64 {
    f64::from(f32::from_bits(word(bytes, at)))
}

/// Inputs for the inferred evaluation.
#[derive(Clone, Copy)]
pub(super) struct Inputs {
    pub temp_c: f64,
    pub volt_uv: f64,
}

fn variable_value(vfe: &Vfe<'_>, index: u8, inputs: Inputs, depth: u8) -> Option<f64> {
    let v = vfe.variable(index)?;
    if depth > 8 {
        return None;
    }
    match v[0] {
        perf::VAR_VOLTAGE => Some(inputs.volt_uv),
        perf::VAR_SENSED_TEMP => Some(inputs.temp_c),
        perf::VAR_SENSED_FUSE => {
            let signed = v[12] & 2 != 0;
            let raw = word(v, 13);
            let raw = if signed {
                f64::from(raw as i32)
            } else {
                f64::from(raw)
            };
            let scale = f64::from(word(v, 17) as i32) / 4096.0;
            let offset = f64::from(word(v, 21) as i32);
            Some(raw * scale + offset)
        }
        perf::VAR_PRODUCT => Some(
            variable_value(vfe, v[9], inputs, depth + 1)?
                * variable_value(vfe, v[10], inputs, depth + 1)?,
        ),
        _ => None,
    }
}

/// Value of one equation (without its `next` chain), clamped to its output
/// range. `None` where the format is unknown (FXP) or an input is missing.
fn equation_value(vfe: &Vfe<'_>, index: u8, inputs: Inputs, depth: u8) -> Option<f64> {
    let e = vfe.equation(index)?;
    if depth > 16 {
        return None;
    }
    let raw = match e[0] {
        perf::EQU_QUADRATIC => {
            let x = variable_value(vfe, e[1], inputs, 0)?;
            f32_at(e, 11) + f32_at(e, 15) * x + f32_at(e, 19) * x * x
        }
        perf::EQU_MINMAX => {
            let a = chain_value(vfe, e[11], inputs, depth + 1)?;
            let b = chain_value(vfe, e[12], inputs, depth + 1)?;
            if e[13] & 1 != 0 {
                a.max(b)
            } else {
                a.min(b)
            }
        }
        perf::EQU_COMPARE => {
            let x = variable_value(vfe, e[1], inputs, 0)?;
            let crit = f32_at(e, 11);
            let hit = match e[17] & 7 {
                0 => x == crit,
                1 => x >= crit,
                2 => x > crit,
                _ => return None,
            };
            chain_value(vfe, if hit { e[15] } else { e[16] }, inputs, depth + 1)?
        }
        _ => return None,
    };
    let (lo, hi) = (f32_at(e, 3), f32_at(e, 7));
    Some(if lo <= hi { raw.clamp(lo, hi) } else { raw })
}

/// An equation plus its `next` chain, summed (inferred meaning of
/// `equ_idx_next`).
fn chain_value(vfe: &Vfe<'_>, index: u8, inputs: Inputs, depth: u8) -> Option<f64> {
    let mut sum = 0.0;
    let mut at = index;
    for _ in 0..16 {
        sum += equation_value(vfe, at, inputs, depth)?;
        at = vfe.equation(at)?[2];
        if at == 0xff {
            return Some(sum);
        }
    }
    None
}

fn kind(e: &perf::Equation) -> &'static str {
    match e[0] {
        1 => "quad",
        2 => "minmax",
        3 => "cmp",
        4 => "quadfxp",
        _ => "?",
    }
}

/// One line per equation reachable from `root` (branches and `next`).
fn tree(vfe: &Vfe<'_>, root: u8) -> String {
    let mut out = String::new();
    let mut todo = std::vec![root];
    let mut seen = Vec::new();
    while let Some(i) = todo.pop() {
        if i == 0xff || seen.contains(&i) || seen.len() > 24 {
            continue;
        }
        seen.push(i);
        let Some(e) = vfe.equation(i) else { continue };
        let mut line = format!(
            "   e{i} {} v{} next {} out {} [{:.4e},{:.4e}]",
            kind(e),
            e[1],
            e[2],
            e[23],
            f32_at(e, 3),
            f32_at(e, 7)
        );
        match e[0] {
            1 => {
                line += &format!(
                    " c {:.6e} {:.6e} {:.6e}",
                    f32_at(e, 11),
                    f32_at(e, 15),
                    f32_at(e, 19)
                )
            }
            4 => {
                line += &format!(
                    " raw out {:08x} {:08x} c {:08x} {:08x} {:08x}",
                    word(e, 3),
                    word(e, 7),
                    word(e, 11),
                    word(e, 15),
                    word(e, 19)
                );
                // Unknown format; with 4 fraction bits the numbers come out
                // as microvolts. Shown as a hypothesis only.
                let q = |at| f64::from(word(e, at) as i32) / 16.0;
                if let Some(x) = variable_value(
                    vfe,
                    e[1],
                    Inputs {
                        temp_c: 25.0,
                        volt_uv: 8e5,
                    },
                    0,
                ) {
                    let y = q(11) + q(15) * x + q(19) * x * x;
                    line += &format!(" | if /16: out [{},{}] value {y:.0}", q(3), q(7));
                }
            }
            2 => {
                line += &format!(
                    " {} of e{} e{}",
                    if e[13] & 1 != 0 { "max" } else { "min" },
                    e[11],
                    e[12]
                );
                todo.extend([e[11], e[12]]);
            }
            3 => {
                line += &format!(
                    " x f{} {:.4e} ? e{} : e{}",
                    e[17] & 7,
                    f32_at(e, 11),
                    e[15],
                    e[16]
                );
                todo.extend([e[15], e[16]]);
            }
            _ => {}
        }
        todo.push(e[2]);
        out += &line;
        out += "\n";
    }
    out
}

fn variables(vfe: &Vfe<'_>) -> String {
    let mut out = String::new();
    for i in 0..vfe.variable_count() as u8 {
        let v = vfe.variable(i).unwrap();
        out += &format!(
            "   v{i} type {} range [{:.4e},{:.4e}] p0 {:08x}",
            v[0],
            f32_at(v, 1),
            f32_at(v, 5),
            word(v, 9)
        );
        if v[0] == perf::VAR_SENSED_FUSE {
            let field = vfe.field(v[9]).unwrap();
            out += &format!(
                " field reg{} bits {}..{} at {:#x} default {} scale {}/4096 offset {}",
                field.0,
                field.1,
                field.2,
                vfe.field_register(field.0).unwrap(),
                word(v, 13) as i32,
                word(v, 17) as i32,
                word(v, 21) as i32
            );
        }
        out += "\n";
    }
    out
}

/// Everything about the regulators and rails of one ROM, as text.
pub(super) fn report(card: &str, rom: &[u8]) -> String {
    let image = Gp100Rom::new(rom).unwrap();
    let t = Gp100Tables::from_rom(&image).unwrap();
    let mut o = format!("== {card}\n");
    for d in t.voltage.devices_iter() {
        o += &format!(
            " dev{} type {} domain {} settle {} us param0 {:06x} min {} max {} base {} scale {} steps {}\n",
            d.index, d.kind, d.volt_domain, d.settle_time_us, d.frequency_hz, d.min_uv, d.max_uv,
            d.base_uv, d.scale_uv, d.steps
        );
        if let Some(period) = d.pwm_period() {
            let volts: Vec<String> = [0x3bu32, 0x41, 79, 87]
                .iter()
                .map(|&duty| format!("{duty}:{}", d.pwm_uv(duty, period).unwrap()))
                .collect();
            o += &format!(
                "   PSV period {period} regs {:x?} uV at duty {}\n",
                d.pwm_registers().unwrap(),
                volts.join(" ")
            );
        }
        if let Some(mask) = d.vid_mask() {
            o += &format!(
                "   VID mask {mask:#x}: code 0 = {} uV, code {mask} = {} uV, min reachable code {}\n",
                d.gpio_vid_uv(0).unwrap(),
                d.gpio_vid_uv(mask).unwrap(),
                (0..=mask).filter(|&c| d.gpio_vid_uv(c).unwrap() >= i64::from(d.min_uv)).max().unwrap()
            );
        }
    }
    let lines: Vec<String> = t
        .gpio
        .vids
        .iter()
        .enumerate()
        .filter_map(|(n, v)| {
            let v = v.as_ref()?;
            Some(format!(
                "VID{n} func {:#x} line {} reg {:#x} def {}",
                v.func,
                v.line,
                t.gpio.vid_register(n).unwrap(),
                u8::from(v.default_high)
            ))
        })
        .collect();
    o += &format!(" gpio {}\n", lines.join(" | "));
    // The VID code the DCB default states give (nouveau gf119_gpio_reset).
    let code = t
        .gpio
        .vids
        .iter()
        .enumerate()
        .filter_map(|(n, v)| Some(u8::from(v.as_ref()?.default_high) << n))
        .sum::<u8>();
    let logic = t.voltage.device_for_domain(volt::DOMAIN_LOGIC).unwrap();
    o += &format!(
        " gpio default VID code {code} -> {:?} uV\n",
        logic.gpio_vid_uv(code)
    );
    let fields: Vec<String> = (0..=255u8)
        .filter_map(|id| {
            let (reg, lo, hi) = t.vfe.field(id)?;
            Some(format!(
                "f{id}:{:#x}[{lo}..{hi}]",
                t.vfe.field_register(reg)?
            ))
        })
        .collect();
    o += &format!(" vfields {}\n", fields.join(" "));
    for r in t.voltage.rails() {
        let e = r.vfe_equations;
        o += &format!(
            " rail{} boot {} rel e{} alt e{} ov e{} pwr {} bootvfe e{} vmin e{} margin e{}\n",
            r.index, r.boot_uv, e[0], e[1], e[2], r.power_equation, e[3], e[4], e[5]
        );
    }
    let p = t.voltage.policy;
    o += &format!(
        " policy type {} master {} slave {} delta min e{} max e{} settle {} us perf_core {}\n",
        p.kind,
        p.master_domain,
        p.slave_domain,
        p.delta_min_equation,
        p.delta_max_equation,
        p.settle_time_intermediate_us,
        t.voltage.perf_core_policy
    );
    o += &variables(&t.vfe);
    o
}

/// The equation trees behind the rail limits and the policy deltas, with
/// the inferred evaluation at fuse defaults for 25 and 85 C and 0.8 V.
pub(super) fn limits(rom: &[u8]) -> String {
    let image = Gp100Rom::new(rom).unwrap();
    let t = Gp100Tables::from_rom(&image).unwrap();
    let mut o = String::new();
    let mut roots: Vec<(String, u8)> = Vec::new();
    for r in t.voltage.rails() {
        let names = ["rel", "alt", "ov", "boot", "vmin", "margin"];
        for (name, &e) in names.iter().zip(&r.vfe_equations) {
            if e != 0xff {
                roots.push((format!("rail{} {name}", r.index), e));
            }
        }
    }
    let p = t.voltage.policy;
    roots.push(("policy delta min".into(), p.delta_min_equation));
    roots.push(("policy delta max".into(), p.delta_max_equation));
    for (name, root) in roots {
        let at = |temp_c| {
            chain_value(
                &t.vfe,
                root,
                Inputs {
                    temp_c,
                    volt_uv: 800_000.0,
                },
                0,
            )
        };
        o += &format!(
            " {name}: e{root} = {:?} (25C) {:?} (85C)\n",
            at(25.0),
            at(85.0)
        );
        o += &tree(&t.vfe, root);
    }
    o
}

fn check(card: &str, rom: &[u8]) {
    let image = Gp100Rom::new(rom).unwrap();
    let t = Gp100Tables::from_rom(&image).unwrap();
    // The type-1 device's param0 low byte is the GPIO VID mask; seven VID
    // lines; two rails on two devices; split-rail policy LOGIC -> SRAM.
    let logic = t.voltage.device_for_domain(volt::DOMAIN_LOGIC).unwrap();
    assert_eq!(logic.vid_mask(), Some(t.gpio.vid_mask), "{card}");
    assert_eq!(t.gpio.vid_mask, 0x7f, "{card}");
    assert_eq!(logic.scale_uv, -6250, "{card}");
    assert_eq!(
        (logic.base_uv, logic.min_uv, logic.max_uv),
        (1_200_000, 487_500, 1_200_000)
    );
    let pwm = t.voltage.device_for_domain(volt::DOMAIN_SRAM).unwrap();
    assert_eq!(pwm.pwm_uv(0x3b, 160), Some(668_750), "{card}");
    assert_eq!(pwm.pwm_uv(87, 160), Some(843_750), "{card}");
    let p = t.voltage.policy;
    assert_eq!(
        (p.master_domain, p.slave_domain),
        (volt::DOMAIN_LOGIC, volt::DOMAIN_SRAM)
    );
    // The DCB default line states (only VID6 high) give VID code 64, which
    // the type-1 device turns into both rails' boot voltage.
    let code = t
        .gpio
        .vids
        .iter()
        .enumerate()
        .filter_map(|(n, v)| Some(u8::from(v.as_ref()?.default_high) << n))
        .sum::<u8>();
    assert_eq!(code, 64, "{card}");
    for rail in t.voltage.rails() {
        assert_eq!(
            logic.gpio_vid_uv(code),
            Some(i64::from(rail.boot_uv)),
            "{card}"
        );
    }
    // Inferred evaluation (single-precision coefficients): over-voltage
    // limit 1.125 V on both rails, reliability limit 1.06875 V at 25 C and
    // 1.0 V at 85 C, SRAM-minus-logic delta 0 to 181.25 mV.
    let at = |e, temp_c| {
        chain_value(
            &t.vfe,
            e,
            Inputs {
                temp_c,
                volt_uv: 800_000.0,
            },
            0,
        )
    };
    for rail in t.voltage.rails() {
        let e = rail.vfe_equations;
        assert_eq!(at(e[2], 25.0), Some(1_125_000.0), "{card}");
        assert_eq!(
            (at(e[0], 25.0), at(e[0], 85.0)),
            (Some(1_068_750.0), Some(1_000_000.0))
        );
    }
    assert_eq!(at(p.delta_min_equation, 25.0), Some(0.0), "{card}");
    assert_eq!(at(p.delta_max_equation, 25.0), Some(181_250.0), "{card}");

    // The production evaluator reproduces the known limits and every present
    // rail or policy root the inferred evaluator above evaluates.
    let defaults = |temp_c: i32| vfe::Inputs::new(temp_c, 800_000).with_vbios_defaults(&t.vfe);
    for temp_c in [25i32, 85] {
        let prod = vfe::rail_limits(&t.vfe, &t.voltage, &defaults(temp_c));
        let mut roots: Vec<(&str, u8, Option<Result<i64, vfe::Refusal>>)> = Vec::new();
        for (index, rail) in t.voltage.rails().iter().enumerate() {
            let names = ["rel", "alt", "ov", "boot", "vmin", "margin"];
            let produced = [
                prod.rails[index].reliability_uv,
                prod.rails[index].alternate_reliability_uv,
                prod.rails[index].over_voltage_uv,
                prod.rails[index].boot_uv,
                prod.rails[index].vmin_uv,
                prod.rails[index].margin_uv,
            ];
            for ((name, &root), ours) in names.iter().zip(&rail.vfe_equations).zip(produced) {
                if root != 0xff {
                    roots.push((name, root, ours));
                }
            }
        }
        for (name, root, ours) in [
            ("delta min", p.delta_min_equation, prod.delta_min_uv),
            ("delta max", p.delta_max_equation, prod.delta_max_uv),
        ] {
            if root != 0xff {
                roots.push((name, root, ours));
            }
        }
        for (name, root, ours) in roots {
            let expected = chain_value(
                &t.vfe,
                root,
                Inputs {
                    temp_c: f64::from(temp_c),
                    volt_uv: 800_000.0,
                },
                0,
            );
            match (expected, ours) {
                (Some(expected), Some(Ok(uv))) => assert!(
                    (uv as f64 - expected).abs() <= 0.5,
                    "{card}: {name} at {temp_c} C: production {uv} uV, inferred {expected}"
                ),
                (None, Some(Err(_))) | (None, None) => {}
                (Some(expected), other) => panic!(
                    "{card}: {name} at {temp_c} C: inferred {expected}, production {other:?}"
                ),
                (None, Some(Ok(uv))) => {
                    panic!("{card}: {name} at {temp_c} C: inferred None, production {uv} uV")
                }
            }
        }
    }
    let prod = vfe::rail_limits(&t.vfe, &t.voltage, &defaults(25));
    for rail in &prod.rails {
        assert_eq!(rail.over_voltage_uv, Some(Ok(1_125_000)), "{card}");
        assert_eq!(rail.reliability_uv, Some(Ok(1_068_750)), "{card}");
    }
    assert_eq!(prod.delta_min_uv, Some(Ok(0)), "{card}");
    assert_eq!(prod.delta_max_uv, Some(Ok(181_250)), "{card}");
    let prod = vfe::rail_limits(&t.vfe, &t.voltage, &defaults(85));
    for rail in &prod.rails {
        assert_eq!(rail.reliability_uv, Some(Ok(1_000_000)), "{card}");
    }
    std::println!("{}{}", report(card, rom), limits(rom));
}

#[test]
fn gp100_rom_rails_0a() {
    match read_rom("0a") {
        Some(rom) => check("0a", &rom),
        None => std::println!(
            "skipped: gp100_rom_rails_0a: $HOME/nvdriver-test/vbios/gp100-0a.rom not found"
        ),
    }
}

#[test]
fn gp100_rom_rails_09() {
    match read_rom("09") {
        Some(rom) => check("09", &rom),
        None => std::println!(
            "skipped: gp100_rom_rails_09: $HOME/nvdriver-test/vbios/gp100-09.rom not found"
        ),
    }
}
