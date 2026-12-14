//! One jellyfish at the requested depth, shared by the group and solo cards.
// Phacellophora camtschatica, three-quarter side view.
use super::Canvas;
use super::Color;
use super::Point;
use super::bezier;
use std::f32::consts::PI;

const SILK: Color = [255, 228, 181];
const HONEY: Color = [255, 171, 68];
const PEARL: Color = [192, 225, 207];

const TUCK_PEAK_SECONDS: f32 = 314. / 100.;

fn ease(t: f32) -> f32 {
    let a = t.clamp(0., 1.);
    a * a * (3. - 2. * a)
}

fn beat(t: f32, start: f32, peak: f32, end: f32) -> f32 {
    let d = (t - start).rem_euclid(6.);
    ease(d / (peak - start)) * (1. - ease((d - peak + start) / (end - peak)))
}

pub(super) fn paint(c: &mut Canvas, (x, y): Point, r: f32, clock: f32, light: f32) {
    // The crown crests while the rim is still spread. The margin
    // travels down and inward later, briefly gathering threads at left.
    let light = light * light;
    let t = clock + 0.09 * (clock * 0.92).sin();
    let crown = beat(
        t, /*start*/ 0.76, /*peak*/ 2.12, /*end*/ 5.32,
    );
    let tuck = beat(t, /*start*/ 1.85, TUCK_PEAK_SECONDS, /*end*/ 5.98);
    let flare = beat(
        t, /*start*/ 0.92, /*peak*/ 1.82, /*end*/ 2.87,
    );
    let h = 0.324 + 0.205 * crown;
    let w = 0.96 - 0.315 * tuck + 0.028 * flare;
    let drop = 0.203 * tuck - 0.041 * flare;
    let depth = 0.146 - 0.031 * tuck;
    let tilt = 0.148 + 0.058 * (0.68 * clock + 0.54).sin();
    let rise = 0.024 * beat(t, /*start*/ 1.47, /*peak*/ 3.42, /*end*/ 6.7);
    let p = |u: f32, v: f32| {
        (
            x + r * (u + tilt * v),
            y + r * (v - 0.563 * tilt * u - rise),
        )
    };
    let side = |s: f32| {
        bezier(&[
            p(0., -h),
            p(s * (0.415 - 0.119 * tuck), -h),
            p(
                s * (0.55 - 0.045 * tuck),
                -h + 0.046 + 0.101 * flare + 0.065 * tuck + 0.012 * s * crown,
            ),
            p(
                s * (0.75 - 0.197 * tuck - 0.09 * flare),
                -0.213 - 0.026 * crown + 0.023 * s * crown,
            ),
            p(
                s * (0.99 - 0.304 * tuck - 0.239 * flare),
                -0.178 + 0.132 * flare,
            ),
            p(
                s * (1.01 - 0.29 * tuck + 0.02 * flare),
                -0.09 + 0.169 * tuck + 0.118 * flare,
            ),
            p(s * w, drop),
        ])
    };
    let rim = |a: f32| {
        let (near, across) = a.sin_cos();
        let lobe = (16. * a).sin();
        p(
            w * across,
            drop + near * (depth + 0.021 * lobe + 0.009 * (32. * a).cos()),
        )
    };
    let close = r > 30.;
    let mut shell = side(-1.);
    shell.reverse();
    shell.extend(side(1.));
    // Reuse exact endpoints of the dome at both ends of each rim.
    let path = |sign: f32| -> [Point; 65] {
        std::array::from_fn(|i| match i {
            0 => p(w, drop),
            64 => p(-w, drop),
            _ => rim(sign * PI * i as f32 / 64.),
        })
    };
    let lip = path(1.);
    let tail = path(-1.);
    // A band of darker water at the foreground shoulder cuts through
    // the overlapping rim of the nearest follower on the group track.
    if close {
        for &q in &shell[1..40] {
            c.glow(q, /*r*/ 5.2, [3, 15, 27], /*alpha*/ 0.78);
        }
    }
    c.glow(p(0., -0.045), r * 1.09, [234, 112, 55], 0.124 * light);
    c.line(&tail, PEARL, 0.36 * light);

    // Each fascicle originates inside one of sixteen sectors. The threads
    // describe the previous width of the skirt when the edge folds under.
    let curtain = |c: &mut Canvas, front: bool| {
        let groups = if close { 8 } else { 4 };
        let count = if close { 3 } else { 1 };
        for k in 0..groups {
            let a = (k as f32 + 0.6) * (PI / groups as f32) * if front { 1. } else { -1. };
            let (near, across) = a.sin_cos();
            for j in 0..count {
                let seed = a * 5.77 + j as f32 * 2.57;
                let len = 1.92 + 0.38 * seed.cos();
                let root = across * 0.91 + 0.024 * seed.sin();
                let slack = 0.12 + 0.88 * ease(-2.96 * across - 1.83);
                let thread: [Point; 57] = std::array::from_fn(|i| {
                    let z = i as f32 / 56. * len;
                    let d = t - (0.75 + 0.09 * seed.sin()) * z;
                    let tight = beat(d, /*start*/ 1.85, TUCK_PEAK_SECONDS, /*end*/ 5.98);
                    let open = beat(
                        d, /*start*/ 0.92, /*peak*/ 1.82, /*end*/ 2.87,
                    );
                    let bend = ease(z * 3.5);
                    let roll = beat(
                        d + 0.126 * seed.sin(),
                        /*start*/ 2.06,
                        /*peak*/ 2.91,
                        /*end*/ 4.19,
                    ) * bend
                        * slack
                        * (1. - 0.84 * ease(z - 0.31));
                    let curl = seed * 0.19 + 11.7 * z - clock * 2.094 + 1.02;
                    let drift = z * (0.074 + 0.067 * (clock * 0.89 - z * 2.1 + seed).sin())
                        + 0.097 * z * (0.91 * clock - 3.5 * z + across).sin();
                    let wave = 0.045 * (clock * 1.07 - 5.7 * z + seed).sin() * bend;
                    let u = root * (0.96 - 0.315 * tight + 0.028 * open) * (1. - 0.49 * z.min(1.4))
                        + drift
                        + wave
                        + roll * (0.153 * across + 0.132 * curl.cos());
                    let v = z + 0.203 * tight - 0.041 * open + near * 0.11 - 0.030
                        + roll * 0.178 * curl.sin();
                    p(u, v)
                });
                let power = if front { 0.383 } else { 0.143 };
                let power = power * light * (1. - 0.23 * j as f32) * (0.68 + 0.32 * across.abs());
                let color = if front { SILK } else { PEARL };
                c.line(&thread[..24], color, power);
                c.line(&thread[23..42], color, power * 0.66);
                c.line(&thread[41..], color, power * 0.34);
            }
        }
    };
    curtain(c, /*front*/ false);
    let crown_len = shell.len();
    shell.extend(tail);
    c.fill(&shell, [233, 165, 113], 0.22 * light);
    shell.truncate(crown_len);

    // The oral sheets start together and gather in short, unequal folds.
    for k in [0, 3, 2, 1] {
        let f = k as f32;
        let root = (f - 1.5) * 0.185;
        let length = [0.89, 1.14, 0.99, 0.85][k];
        let mut folds = Vec::with_capacity(70);
        let mut border = Vec::with_capacity(35);
        for i in 0..=34 {
            let z = i as f32 / 34.;
            let sweep = beat(
                t - 0.8 * z,
                /*start*/ 1.45,
                /*peak*/ 2.7,
                /*end*/ 5.7,
            );
            let turn = 0.96 * clock + 2.37 * f - 13.1 * z;
            let fan = 1.08 + 0.3 * (PI * z).sin() - 0.58 * z - 0.19 * sweep;
            let u = root * fan
                + 0.072 * z * z
                + 0.065 * z * (0.71 * clock + f - 4. * z).cos()
                + 0.054 * turn.sin();
            let v = length * z - 0.16 - 0.031 * crown + 0.029 * (2. * turn).cos();
            let size = (0.109 + 0.029 * (2.9 * turn + f).cos() + 0.029 * (turn + 1.7).sin())
                * (1. - ease((z - 0.62) / 0.38));
            folds.push(p(u - size, v + 0.032 * turn.cos()));
            border.push(p(u + size, v - 0.029 * turn.cos()));
        }
        folds.extend(border.iter().rev());
        let near = k == 1 || k == 2;
        let light = if close { light } else { light * 0.59 };
        c.fill(
            &folds,
            if near { HONEY } else { [212, 126, 58] },
            light * if near { 0.53 } else { 0.36 },
        );
        c.line(
            &folds,
            if near { SILK } else { HONEY },
            light * if near { 0.64 } else { 0.53 },
        );
    }

    // Irregular amber interior visible through the outer wall.
    let core_y = -0.110 - 0.095 * crown + 0.038 * tuck;
    c.glow(p(0., core_y), r * 0.465, HONEY, 0.45 * light);
    for k in [2, 0, 3, 1] {
        let f = k as f32;
        let cx = (f - 1.5) * (0.188 - 0.034 * crown);
        let cy = core_y + 0.044 * (f * 4.7).sin() + 0.036 * cx.abs();
        let rx = 0.202 - 0.031 * crown;
        let ry = 0.102 + 0.052 * crown;
        let mass: [Point; 33] = std::array::from_fn(|i| {
            let a = PI * i as f32 / 16.;
            let b = 1. + 0.09 * (4. * a + f).sin() + 0.056 * (9. * a - f).sin();
            p(cx + rx * b * a.cos(), cy + ry * b * a.sin())
        });
        c.fill(&mass, [255, 157, 38], 0.79 * light);
        c.line(&mass[16..], SILK, 0.58 * light);
        c.glow(
            p(cx - 0.035, cy - 0.036),
            r * 0.138,
            [255, 232, 126],
            0.73 * light,
        );
    }

    curtain(c, /*front*/ true);
    shell.extend(&lip);
    c.fill(&shell, [250, 214, 171], 0.171 * light);
    c.line(&shell, SILK, 0.8 * light);
    // The thin front of the bell shows the amber tissue beneath.
    if close {
        for k in 0..8 {
            let a = (k as f32 + 0.59) * PI / 8.;
            let q = a.cos();
            let channel = bezier(&[
                p(q * 0.408, -h + 0.101),
                p(q * 0.74, -h + 0.174),
                p(q * w * 1.12, drop + 0.015),
                rim(a),
            ]);
            c.line(&channel, SILK, 0.33 * light);
        }
    }
    c.line(&lip, SILK, 0.43 * light);
    c.line(&shell[6..28], PEARL, 0.91 * light);
    if close {
        for i in 0..8 {
            let a = PI * (i as f32 + 0.25) / 8.;
            let glint = 0.48 + 0.26 * (a + 0.46).sin();
            c.glow(rim(a), /*r*/ 2.56, SILK, light * glint);
        }
        for &q in &shell[3..11] {
            c.glow((q.0 + 0.82, q.1), /*r*/ 2.3, PEARL, 0.51 * light);
        }
    }
    for &q in &shell[4..28] {
        c.glow(
            q,
            if close { 2.57 } else { 1.36 },
            [255, 225, 169],
            0.265 * light,
        );
    }
}
