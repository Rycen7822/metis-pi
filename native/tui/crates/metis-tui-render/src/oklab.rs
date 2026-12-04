//! Oklab, OKLCH, and OKHSL <-> sRGB color conversions and perceptual mixing.
//!
//! Port of `references/pi/packages/tui/src/oklab.ts`, derived from Björn
//! Ottosson's reference implementation (https://bottosson.github.io/posts/colorpicker/,
//! MIT license).

use std::f64::consts::PI;

type Vec3 = [f64; 3];
type Mat3 = [Vec3; 3];

const LINEAR_SRGB_TO_LMS: Mat3 = [
    [0.4122214694707629, 0.5363325372617349, 0.0514459932675022],
    [0.2119034958178251, 0.6806995506452344, 0.1073969535369405],
    [0.0883024591900564, 0.2817188391361215, 0.6299787016738222],
];

const LMS_TO_LAB: Mat3 = [
    [0.210454268309314, 0.793617774702305, -0.0040720430116193],
    [1.9779985324311684, -2.42859224204858, 0.450593709617411],
    [0.0259040424655478, 0.7827717124575296, -0.8086757549230774],
];

const LAB_TO_LMS: Mat3 = [
    [1.0, 0.3963377773761749, 0.2158037573099136],
    [1.0, -0.1055613458156586, -0.0638541728258133],
    [1.0, -0.0894841775298119, -1.2914855480194092],
];

const LMS_TO_LINEAR_SRGB: Mat3 = [
    [4.076_741_636_075_958, -3.307_711_539_258_063, 0.230_969_903_182_104_3],
    [-1.268_437_973_285_031_5, 2.609_757_349_287_688, -0.341_319_376_002_657],
    [-0.004_196_076_138_675_6, -0.703_418_617_935_936_2, 1.707_614_694_074_611_7],
];

const SATURATION_FIT: [([f64; 2], [f64; 5]); 3] = [
    (
        [-1.8817031, -0.80936501],
        [1.19086277, 1.76576728, 0.59662641, 0.75515197, 0.56771245],
    ),
    (
        [1.8144408, -1.19445267],
        [0.73956515, -0.45954404, 0.08285427, 0.12541073, -0.14503204],
    ),
    (
        [0.13110758, 1.81333971],
        [1.35733652, -0.00915799, -1.1513021, -0.50559606, 0.00692167],
    ),
];

const K1: f64 = 0.206;
const K2: f64 = 0.03;
const K3: f64 = (1.0 + K1) / (1.0 + K2);

/// OKLCH channels: lightness `0..=1`, chroma `>= 0`, hue in degrees `0..360`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Oklch {
    pub l: f64,
    pub c: f64,
    pub h: f64,
}

/// OKHSL channels: hue in degrees `0..360`, saturation `0..=1`, lightness `0..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Okhsl {
    pub h: f64,
    pub s: f64,
    pub l: f64,
}

fn mul3(m: &Mat3, v: Vec3) -> Vec3 {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn dot3(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn srgb_to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(v: f64) -> f64 {
    if v > 0.0031308 {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    } else {
        12.92 * v
    }
}

fn oklab_to_okhsl_l(x: f64) -> f64 {
    0.5 * (K3 * x - K1 + ((K3 * x - K1).powi(2) + 4.0 * K2 * K3 * x).sqrt())
}

fn okhsl_to_oklab_l(x: f64) -> f64 {
    (x * x + K1 * x) / (K3 * (x + K2))
}

/// Convert Oklab `[L, a, b]` to linear sRGB `[r, g, b]` (may be out of `[0, 1]` gamut).
pub fn oklab_to_linear_srgb(lab: Vec3) -> Vec3 {
    let lms = mul3(&LAB_TO_LMS, lab);
    mul3(
        &LMS_TO_LINEAR_SRGB,
        [lms[0].powi(3), lms[1].powi(3), lms[2].powi(3)],
    )
}

/// Convert linear sRGB `[r, g, b]` to Oklab `[L, a, b]`.
pub fn linear_srgb_to_oklab(rgb: Vec3) -> Vec3 {
    let lms = mul3(&LINEAR_SRGB_TO_LMS, rgb);
    mul3(&LMS_TO_LAB, [lms[0].cbrt(), lms[1].cbrt(), lms[2].cbrt()])
}

/// Convert 8-bit sRGB channels to Oklab `[L, a, b]`.
pub fn rgb_to_oklab(r: u8, g: u8, b: u8) -> Vec3 {
    linear_srgb_to_oklab([
        srgb_to_linear(f64::from(r) / 255.0),
        srgb_to_linear(f64::from(g) / 255.0),
        srgb_to_linear(f64::from(b) / 255.0),
    ])
}

/// Convert linear sRGB `[r, g, b]` to clamped 8-bit sRGB `(r, g, b)`.
pub fn linear_srgb_to_rgb(linear: Vec3) -> (u8, u8, u8) {
    let chan = |v: f64| -> u8 { (linear_to_srgb(v).clamp(0.0, 1.0) * 255.0).round() as u8 };
    (chan(linear[0]), chan(linear[1]), chan(linear[2]))
}

fn is_in_srgb_gamut(linear: Vec3) -> bool {
    const EPS: f64 = 1e-7;
    linear.iter().all(|&c| (-EPS..=1.0 + EPS).contains(&c))
}

/// Convert OKLCH to 8-bit sRGB, keeping hue fixed and bisecting chroma into gamut.
pub fn oklch_to_rgb(oklch: Oklch) -> (u8, u8, u8) {
    let rad = oklch.h * PI / 180.0;
    let cos = rad.cos();
    let sin = rad.sin();
    let at_chroma = |c: f64| oklab_to_linear_srgb([oklch.l, c * cos, c * sin]);

    let direct = at_chroma(oklch.c);
    if is_in_srgb_gamut(direct) {
        return linear_srgb_to_rgb(direct);
    }

    let mut linear = at_chroma(0.0);
    let mut low = 0.0;
    let mut high = oklch.c;
    for _ in 0..20 {
        let mid = 0.5 * (low + high);
        let candidate = at_chroma(mid);
        if is_in_srgb_gamut(candidate) {
            low = mid;
            linear = candidate;
        } else {
            high = mid;
        }
    }
    linear_srgb_to_rgb(linear)
}

/// Convert 8-bit sRGB to OKLCH.
pub fn rgb_to_oklch(r: u8, g: u8, b: u8) -> Oklch {
    let [l, a, bb] = rgb_to_oklab(r, g, b);
    let c = a.hypot(bb);
    let h = (bb.atan2(a) * 180.0 / PI).rem_euclid(360.0);
    Oklch { l, c, h }
}

fn lms_slopes(a: f64, b: f64) -> Vec3 {
    [
        LAB_TO_LMS[0][1] * a + LAB_TO_LMS[0][2] * b,
        LAB_TO_LMS[1][1] * a + LAB_TO_LMS[1][2] * b,
        LAB_TO_LMS[2][1] * a + LAB_TO_LMS[2][2] * b,
    ]
}

fn max_saturation(a: f64, b: f64) -> f64 {
    let channel = SATURATION_FIT
        .iter()
        .enumerate()
        .find_map(|(idx, ([x, y], _))| (idx == 2 || x * a + y * b > 1.0).then_some(idx))
        .unwrap_or(2);
    let [k0, k1, k2, k3, k4] = SATURATION_FIT[channel].1;
    let weights = LMS_TO_LINEAR_SRGB[channel];
    let sat = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;

    let slopes = lms_slopes(a, b);
    let base = [
        1.0 + sat * slopes[0],
        1.0 + sat * slopes[1],
        1.0 + sat * slopes[2],
    ];
    let f = dot3(weights, [base[0].powi(3), base[1].powi(3), base[2].powi(3)]);
    let f1 = dot3(
        weights,
        [
            3.0 * slopes[0] * base[0].powi(2),
            3.0 * slopes[1] * base[1].powi(2),
            3.0 * slopes[2] * base[2].powi(2),
        ],
    );
    let f2 = dot3(
        weights,
        [
            6.0 * slopes[0].powi(2) * base[0],
            6.0 * slopes[1].powi(2) * base[1],
            6.0 * slopes[2].powi(2) * base[2],
        ],
    );
    sat - (f * f1) / (f1 * f1 - 0.5 * f * f2)
}

fn cusp(a: f64, b: f64) -> (f64, f64) {
    let sat = max_saturation(a, b);
    let rgb = oklab_to_linear_srgb([1.0, sat * a, sat * b]);
    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
    let l = (1.0 / max_c).cbrt();
    (l, l * sat)
}

fn max_chroma(a: f64, b: f64, l: f64, (cusp_l, cusp_c): (f64, f64)) -> f64 {
    if l <= cusp_l {
        return (cusp_c * l) / cusp_l;
    }
    let t = (cusp_c * (l - 1.0)) / (cusp_l - 1.0);
    let slopes = lms_slopes(a, b);
    let lms = [l + t * slopes[0], l + t * slopes[1], l + t * slopes[2]];
    let cubes = [lms[0].powi(3), lms[1].powi(3), lms[2].powi(3)];
    let first = [
        3.0 * slopes[0] * lms[0].powi(2),
        3.0 * slopes[1] * lms[1].powi(2),
        3.0 * slopes[2] * lms[2].powi(2),
    ];
    let second = [
        6.0 * slopes[0].powi(2) * lms[0],
        6.0 * slopes[1].powi(2) * lms[1],
        6.0 * slopes[2].powi(2) * lms[2],
    ];
    let mut min_step = f64::MAX;
    for row in LMS_TO_LINEAR_SRGB {
        let f = dot3(row, cubes) - 1.0;
        let f1 = dot3(row, first);
        let f2 = dot3(row, second);
        let u = f1 / (f1 * f1 - 0.5 * f * f2);
        if u >= 0.0 {
            min_step = min_step.min(-f * u);
        }
    }
    t + min_step
}

fn chroma_stops(l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let peak = cusp(a, b);
    let c_max = max_chroma(a, b, l, peak);
    let k = c_max / (l * (peak.1 / peak.0)).min((1.0 - l) * (peak.1 / (1.0 - peak.0)));
    let mid_s = 0.11516993
        + 1.0
            / (7.4477897
                + 4.1590124 * b
                + a * (-2.19557347
                    + 1.75198401 * b
                    + a * (-2.13704948 - 10.02301043 * b
                        + a * (-4.24894561 + 5.38770819 * b + 4.69891013 * a))));
    let mid_t = 0.11239642
        + 1.0
            / (1.6132032 - 0.68124379 * b
                + a * (0.40370612
                    + 0.90148123 * b
                    + a * (-0.27087943
                        + 0.6122399 * b
                        + a * (0.00299215 - 0.45399568 * b - 0.14661872 * a))));
    let c_mid =
        0.9 * k * (1.0 / (1.0 / (l * mid_s).powi(4) + 1.0 / ((1.0 - l) * mid_t).powi(4)))
            .sqrt()
            .sqrt();
    let c0 = (1.0 / (1.0 / (l * 0.4).powi(2) + 1.0 / ((1.0 - l) * 0.8).powi(2))).sqrt();
    (c0, c_mid, c_max)
}

/// Convert OKHSL (`h` degrees, `s` 0..=1, `l` 0..=1) to 8-bit sRGB.
pub fn okhsl_to_rgb(okhsl: Okhsl) -> (u8, u8, u8) {
    let l = okhsl_to_oklab_l(okhsl.l.clamp(0.0, 1.0));
    let s = okhsl.s.clamp(0.0, 1.0);
    let mut lab = [l, 0.0, 0.0];
    if l > 0.0 && l < 1.0 && s > 0.0 {
        let angle = 2.0 * PI * okhsl.h.rem_euclid(360.0) / 360.0;
        let a = angle.cos();
        let b = angle.sin();
        let (c0, c_mid, c_max) = chroma_stops(l, a, b);
        let chroma = if s < 0.8 {
            let t = 1.25 * s;
            let k1 = 0.8 * c0;
            (t * k1) / (1.0 - (1.0 - k1 / c_mid) * t)
        } else {
            let t = 5.0 * (s - 0.8);
            let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
            c_mid + (t * k1) / (1.0 - (1.0 - k1 / (c_max - c_mid)) * t)
        };
        lab = [l, chroma * a, chroma * b];
    }
    linear_srgb_to_rgb(oklab_to_linear_srgb(lab))
}

/// Convert 8-bit sRGB to OKHSL.
pub fn rgb_to_okhsl(r: u8, g: u8, b: u8) -> Okhsl {
    let [l, lab_a, lab_b] = rgb_to_oklab(r, g, b);
    let chroma = lab_a.hypot(lab_b);
    let lightness = oklab_to_okhsl_l(l);
    if chroma < 1e-9 || lightness <= 0.0 || lightness >= 1.0 {
        return Okhsl {
            h: 0.0,
            s: 0.0,
            l: lightness.clamp(0.0, 1.0),
        };
    }
    let hue = (lab_b.atan2(lab_a) * 180.0 / PI).rem_euclid(360.0);
    let (c0, c_mid, c_max) = chroma_stops(l, lab_a / chroma, lab_b / chroma);
    let sat = if chroma < c_mid {
        let k1 = 0.8 * c0;
        0.8 * (chroma / (k1 + (1.0 - k1 / c_mid) * chroma))
    } else {
        let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
        let offset = chroma - c_mid;
        0.8 + 0.2 * (offset / (k1 + (1.0 - k1 / (c_max - c_mid)) * offset))
    };
    Okhsl {
        h: hue,
        s: sat.clamp(0.0, 1.0),
        l: lightness,
    }
}

/// Perceptually interpolate two sRGB colors in OKLCH space (`t` in `0.0..=1.0`).
pub fn mix_rgb_oklch(first: (u8, u8, u8), second: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let a = rgb_to_oklch(first.0, first.1, first.2);
    let b = rgb_to_oklch(second.0, second.1, second.2);
    let first_h = if a.c < 1e-7 { b.h } else { a.h };
    let second_h = if b.c < 1e-7 { first_h } else { b.h };
    let hue_delta = ((second_h - first_h + 540.0).rem_euclid(360.0)) - 180.0;
    oklch_to_rgb(Oklch {
        l: a.l + (b.l - a.l) * t,
        c: a.c + (b.c - a.c) * t,
        h: (first_h + hue_delta * t).rem_euclid(360.0),
    })
}

/// Linearly interpolate two sRGB colors in sRGB space (`t` in `0.0..=1.0`).
pub fn mix_rgb_srgb(first: (u8, u8, u8), second: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let lerp = |a: u8, b: u8| -> u8 { (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8 };
    (
        lerp(first.0, second.0),
        lerp(first.1, second.1),
        lerp(first.2, second.2),
    )
}

/// Squared Euclidean distance in Oklab perceptual color space.
pub fn oklab_distance_sq(a: Vec3, b: Vec3) -> f64 {
    let dl = a[0] - b[0];
    let da = a[1] - b[1];
    let db = a[2] - b[2];
    dl * dl + da * da + db * db
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oklch_and_okhsl_roundtrip_primaries_and_grays() {
        for rgb in [(0, 0, 0), (255, 255, 255), (128, 128, 128), (58, 150, 221), (209, 131, 232)] {
            let lch = rgb_to_oklch(rgb.0, rgb.1, rgb.2);
            let back = oklch_to_rgb(lch);
            assert!(
                (i16::from(rgb.0) - i16::from(back.0)).abs() <= 1
                    && (i16::from(rgb.1) - i16::from(back.1)).abs() <= 1
                    && (i16::from(rgb.2) - i16::from(back.2)).abs() <= 1,
                "oklch roundtrip failed for {rgb:?} -> {back:?}"
            );

            let hsl = rgb_to_okhsl(rgb.0, rgb.1, rgb.2);
            let back_hsl = okhsl_to_rgb(hsl);
            assert!(
                (i16::from(rgb.0) - i16::from(back_hsl.0)).abs() <= 2
                    && (i16::from(rgb.1) - i16::from(back_hsl.1)).abs() <= 2
                    && (i16::from(rgb.2) - i16::from(back_hsl.2)).abs() <= 2,
                "okhsl roundtrip failed for {rgb:?} -> {back_hsl:?}"
            );
        }
        // Out-of-gamut white at L=1 must clamp cleanly to white.
        assert_eq!(oklch_to_rgb(Oklch { l: 1.0, c: 0.3, h: 150.0 }), (255, 255, 255));
    }

    #[test]
    fn oklch_mixing_endpoints_and_midpoint() {
        let a = (58, 150, 221);
        let b = (197, 15, 31);
        assert_eq!(mix_rgb_oklch(a, b, 0.0), a);
        assert_eq!(mix_rgb_oklch(a, b, 1.0), b);
        let mid = mix_rgb_oklch(a, b, 0.5);
        assert_ne!(mid, a);
        assert_ne!(mid, b);
    }
}
