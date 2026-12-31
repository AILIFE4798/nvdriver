//! Curve fields of a GV100 UNIT_FAN class-0x17 policy SET row.

use crate::le::idx;

/// Offset of the middle point and the two slopes within a class-0x17 row.
pub const FAN_POLICY_CURVE_OFFSET: usize = 0x28;
/// Size of that subrecord, excluding the rest of the policy row.
pub const FAN_POLICY_CURVE_BYTES: usize = 0x1c;

/// Raw units of a v1 ROM curve point, as unpacked by `_nv013030rm`.
#[derive(Clone, Copy)]
pub struct FanPolicyCurvePoint {
    /// Temperature in 1/32 °C.
    pub temperature_q5: u16,
    /// ROM duty-cycle percentage byte.
    pub pwm_percent: u8,
    pub rpm: u16,
}

impl FanPolicyCurvePoint {
    fn pwm_q16(self) -> u32 {
        super::rom_percent_q16(self.pwm_percent)
    }

    fn slopes_to(self, next: Self) -> Option<(i32, i32)> {
        let interval = i32::from(next.temperature_q5.checked_sub(self.temperature_q5)?) << 3;
        if interval == 0 {
            return None;
        }
        let pwm_delta = next.pwm_q16().checked_sub(self.pwm_q16())? as i32;
        let rpm_delta = i32::from(next.rpm.checked_sub(self.rpm)?);
        let half = interval >> 1;
        // _nv027098rm shifts and adds in 32 bits before signed idiv. Retain
        // the low word, including the sign after an RPM numerator wraps.
        let pwm = (((pwm_delta << 8) + half) / interval) << 8;
        let rpm = (rpm_delta << 16).wrapping_add(half) / interval;
        Some((pwm, rpm))
    }
}

/// Encodes the middle point and two interleaved PWM/RPM slope pairs.
/// Increasing temperatures and nondecreasing PWM and RPM are required.
/// Refusal leaves all output bytes untouched. Cooler-specific limits and
/// policy admission belong to the caller.
pub fn write_fan_policy_curve(
    out: &mut [u8; FAN_POLICY_CURVE_BYTES],
    [low, middle, high]: [FanPolicyCurvePoint; 3],
) -> Option<()> {
    let (low_pwm, low_rpm) = low.slopes_to(middle)?;
    let (high_pwm, high_rpm) = middle.slopes_to(high)?;

    idx::put_u32(out, 0x00, u32::from(middle.temperature_q5) << 3);
    idx::put_u32(out, 0x04, middle.pwm_q16());
    idx::put_u32(out, 0x08, u32::from(middle.rpm));
    idx::put_u32(out, 0x0c, low_pwm as u32);
    idx::put_u32(out, 0x10, low_rpm as u32);
    idx::put_u32(out, 0x14, high_pwm as u32);
    idx::put_u32(out, 0x18, high_rpm as u32);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUADRO: [FanPolicyCurvePoint; 3] = [
        FanPolicyCurvePoint {
            temperature_q5: 0x0540,
            pwm_percent: 28,
            rpm: 1100,
        },
        FanPolicyCurvePoint {
            temperature_q5: 0x0a66,
            pwm_percent: 62,
            rpm: 2480,
        },
        FanPolicyCurvePoint {
            temperature_q5: 0x0ac0,
            pwm_percent: 81,
            rpm: 3770,
        },
    ];

    #[test]
    fn fan_policy_curve_matches_archived_quadro_words() {
        let mut out = [0xa5; FAN_POLICY_CURVE_BYTES];
        assert_eq!(write_fan_policy_curve(&mut out, QUADRO), Some(()));
        assert_eq!(
            out,
            [
                0x30, 0x53, 0, 0, 0xb8, 0x9e, 0, 0, 0xb0, 9, 0, 0, 0, 0x1d, 2, 0, 0x81, 0x21, 0, 0,
                0, 0x4b, 0x11, 0, 0xab, 0xca, 1, 0,
            ],
        );
    }

    #[test]
    fn fan_policy_curve_retains_signed_low_word_before_division() {
        let points = [
            FanPolicyCurvePoint {
                temperature_q5: 0,
                pwm_percent: 0,
                rpm: 0,
            },
            FanPolicyCurvePoint {
                temperature_q5: 1,
                pwm_percent: 0,
                rpm: 32_768,
            },
            FanPolicyCurvePoint {
                temperature_q5: 2,
                pwm_percent: 0,
                rpm: 32_768,
            },
        ];
        let mut out = [0xa5; FAN_POLICY_CURVE_BYTES];
        assert_eq!(write_fan_policy_curve(&mut out, points), Some(()));
        // ((0x8000_0000 + 4) as i32) / 8, truncating toward zero.
        assert_eq!(idx::u32(&out, 0x10), 0xf000_0001);
        assert_eq!(idx::u32(&out, 0x18), 0);
    }

    #[test]
    fn fan_policy_curve_preserves_all_bytes_on_second_segment_refusal() {
        let mut out = [0xa5; FAN_POLICY_CURVE_BYTES];
        let [low, middle, high] = QUADRO;
        for invalid in [
            FanPolicyCurvePoint {
                temperature_q5: middle.temperature_q5,
                ..high
            },
            FanPolicyCurvePoint {
                pwm_percent: middle.pwm_percent - 1,
                ..high
            },
            FanPolicyCurvePoint {
                rpm: middle.rpm - 1,
                ..high
            },
        ] {
            assert_eq!(
                write_fan_policy_curve(&mut out, [low, middle, invalid]),
                None
            );
            assert_eq!(out, [0xa5; FAN_POLICY_CURVE_BYTES]);
        }
    }
}
