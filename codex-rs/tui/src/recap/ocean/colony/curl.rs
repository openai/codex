//! The Vermilion Curl (Marrus claudanielis). The stem and bells move in row-height
//! units, then project onto the same 3:4 pixels as the other colony.
use super::ASPECT;
use super::Color;
use super::Picture;
use super::Point;
use super::ease;
use std::f64::consts::PI;
use std::f64::consts::TAU;

const GLINT: Color = [224, 255, 233];
const RIM: Color = [139, 244, 217];
const IRIS: Color = [112, 177, 207];
const GOLD: Color = [255, 199, 103];
const CREAM: Color = [255, 235, 158];
const CORAL: Color = [254, 114, 65];
const BLOOD: Color = [183, 54, 53];
const ROSE: Color = [245, 130, 101];

fn pulse(time: f64, i: f64, side: f64) -> f64 {
    // Stagger the squeeze and slower refill by rank and distance from the float.
    let delay = 0.097 * i + 0.031 * (2.2 * i).sin() + 0.079 * side;
    let mut squeeze = 0.;
    for (onset, power, stagger) in [
        (2.53, 1., 0.57),
        (3.21, 0.69, 0.78),
        (6.21, 0.86, 0.91),
        (6.95, 1., 0.58),
        (7.72, 0.58, 0.63),
    ] {
        let t = (time - onset - delay * stagger + 9.) % 9.;
        squeeze += power * ease(t / 0.19) * (1. - ease((t - 0.20) / 0.48));
    }
    // The two smallest bells on one side initiate each turn.
    if i < 2. {
        let t = time - if side > 0. { 0.14 } else { 4.93 } - 0.108 * i;
        squeeze += 0.89 * ease(t / 0.14) * (1. - ease((t - 0.16) / 0.32));
        squeeze += 0.63 * ease((t - 0.39) / 0.17) * (1. - ease((t - 0.58) / 0.36));
    }
    squeeze.min(1.)
}

// Two bursts against a current give way to a glide across the loop boundary.
fn drift(time: f64) -> f64 {
    let t = (time + 9.) % 9.;
    9.2 * ease((t - 2.58) / 1.62) + 12.6 * ease((t - 6.36) / 2.09) - 21.8 * t / 9. + 3.7
}

fn pitch(t: f64) -> f64 {
    -0.397 - 0.161 * (t - 0.33).cos() - 0.107 * (2. * t - 4.94).cos()
}

struct Pose {
    phase: f64,
    // Each point on the feeding stem carries the angle of its local tangent.
    stem: [(Point, f64); 101],
}

impl Pose {
    fn at(time: f64) -> Self {
        let w = (time + 0.04) * TAU / 9.;
        let mut x = 187.9 + drift(time - 0.19);
        let mut y = 71. - 0.41 * drift(time - 0.28) + 2.1 * (w - 0.52).sin();
        let mut stem = [((x, y), pitch(w - 0.24)); 101];

        // Integrate the delayed bend by arc length to keep the bracts together.
        for (i, segment) in stem.iter_mut().enumerate().skip(1) {
            let k = (i as f64 - 0.5) / 100.;
            let t = w - 1.1 * k;
            let start = 0.25 + 0.031 * (t + 0.51).sin();
            let turn = ((k - start) / (1. - start)).max(0.);
            let blend = (k / start).min(1.);
            let curl = pitch(t - 0.24) * (1. - blend)
                + (0.25 + 0.094 * (t + 0.04).sin()) * blend
                + (3.71 + 0.71 * (t - 0.78).cos()) * turn.powf(1.19)
                + 0.062 * (4. * t - k * 7.).sin() * (PI * k).sin();
            let open = (0.5 + 0.5 * (w - 0.46 * k - 4.04).cos()).powi(2);
            let sweep = 0.34 * ease((k - 0.25) / 0.29) - 2.3 * ease((k - 0.77) / 0.23);
            let angle = curl + open * sweep;
            let ds = 0.954 * (1. - 0.089 * open * ease((k - 0.48) / 0.4));
            x -= ds * angle.cos();
            y -= ds * angle.sin();
            *segment = ((x, y), angle);
        }
        Self { phase: w, stem }
    }

    #[inline(never)]
    fn back(&self, k: usize, offset: f64, along: f64) -> Point {
        let ((x, y), a) = self.stem[k];
        let (s, c) = a.sin_cos();
        (
            ASPECT * (x + s * offset - c * along),
            y - c * offset - s * along,
        )
    }

    // The front bells overlap in projection as the float turns away.
    #[inline(never)]
    fn head(&self, distance: f64, surface: f64) -> Point {
        let w = self.phase;
        let (x, y) = self.stem[0].0;
        let k = distance / 46.;
        let yaw = (0.5 + 0.5 * (w + 0.38 * k - 3.81).cos()).powi(4);
        let a = pitch(w - 0.26 + 0.52 * k) + 0.14 * yaw * (k - 0.45);
        let b = a + 0.15 * yaw * k;
        let length = distance * (1. - 0.19 * yaw - 0.026 * (w + 0.51).sin());
        let u = length * a.cos() + surface * b.sin();
        let v = length * a.sin() - surface * b.cos();
        (ASPECT * (x + u), y + v)
    }
}

fn bell(c: &mut Picture, pose: &Pose, time: f64, side: f64, i: f64) {
    let w = pose.phase;
    let size = 1.04 - 0.45 * (-i * 0.57).exp();
    let press = pulse(time, i, side);
    let roll = side * (w + 0.12 * i - 0.67).sin();
    let spot = 39. - 4.5 * i - 0.237 * i * i + side * (0.86 + 0.15 * i);
    let reach = side
        * (10.65 * size - 1.97 * press)
        * if side > 0. { 1. } else { 0.86 }
        * (1. + 0.068 * roll);
    let breadth = (5.1 + 0.39 * i) * (1. - 0.122 * press);
    let lit = 0.5 + 0.5 * (2. * w + i * 0.86 + side * 0.7).cos();
    let power = if side > 0. { 0.81 } else { 0.56 } + 0.148 * lit;
    let p = |a, b| {
        pose.head(
            spot + (a - 0.22 * b + 0.068 * roll * b) * breadth,
            reach * b,
        )
    };
    let skin = [
        p(-0.42, 0.01),
        p(0.28, 0.022),
        p(0.47, 0.13),
        p(0.52, 0.38),
        p(0.39, 0.73),
        p(0.25, 0.95),
        p(0.02, 1.),
        p(-0.39, 0.93),
        p(-0.6, 0.77),
        p(-0.69, 0.45),
        p(-0.59, 0.15),
    ];
    c.polygon(&skin, [67, 158, 168], 0.30 * power);
    let shadow = [
        p(-0.48, 0.08),
        p(0.15, 0.03),
        p(-0.14, 0.24),
        p(-0.35, 0.58),
        p(-0.52, 0.59),
    ];
    c.polygon(&shadow, [44, 92, 123], /*alpha*/ 0.44);
    c.line(&skin[7..], IRIS, /*stroke*/ 0.55, 0.38 * power);
    c.line(&skin[..6], RIM, /*stroke*/ 0.63, 0.57 * power);
    let shoulder = [
        p(0.15, 0.1),
        p(0.46, 0.19),
        p(0.48, 0.56),
        p(0.28, 0.87),
        p(0.24, 0.47),
    ];
    c.polygon(&shoulder, RIM, 0.17 * power);
    let seam = [p(0.06, 0.09), p(0.16, 0.23), p(0.19, 0.47), p(0.02, 0.79)];
    c.line(&seam, IRIS, /*stroke*/ 0.36, 0.5 * power);
    let canal = [p(-0.13, 0.), p(-0.35, 0.24), p(-0.41, 0.41), p(-0.23, 0.73)];
    c.line(&canal, ROSE, /*stroke*/ 0.43, 0.49 * power);
    let light = [p(0.43, 0.26), p(0.43, 0.43), p(0.36, 0.67)];
    c.line(
        &light,
        GLINT,
        /*stroke*/ 0.79,
        (0.28 + 0.71 * lit) * power,
    );
    let sparkle = (0.5 + 0.5 * (w * 2. + i * 1.66 + side * 2.4).cos()).powi(2);
    c.jewel(p(-0.14, 0.47), /*radius*/ 0.77, GLINT, 0.78 * sparkle);
    c.shine(p(0.26, 0.43), /*radius*/ 2.6, RIM, 0.13 * lit * power);

    // Pinch the aperture separately from the glass shoulder.
    let opening = 1. - press * 0.62;
    let lip: [Point; 11] = std::array::from_fn(|k| {
        let (s, cos) = (k as f64 / 10. * TAU).sin_cos();
        p(
            -0.10 + opening * (0.41 * cos - 0.07 * s),
            0.838 + 0.085 * opening * cos + opening * 0.19 * s,
        )
    });
    c.polygon(&lip, [7, 25, 47], /*alpha*/ 0.77);
    c.line(&lip[5..], ROSE, /*stroke*/ 0.47, 0.55 * power);
    c.line(&lip[..6], CORAL, /*stroke*/ 0.8, 0.82 * power);
    c.line(
        &lip[1..4],
        GOLD,
        /*stroke*/ 0.59,
        (0.29 + 0.56 * lit) * power,
    );
    c.jewel(lip[1], 0.47 + 0.2 * lit, CREAM, power * (0.55 + 0.26 * lit));
    c.shine(
        lip[2],
        /*radius*/ 2.4,
        GOLD,
        0.115 * power * (0.5 + lit),
    );
    c.jewel(
        p(0.14, 0.35),
        /*radius*/ 0.43,
        GLINT,
        0.58 * lit * power,
    );
}

// Tentacles attach to the feeding region. The longer the thread, the later
// its tip follows a change in flow.
fn tentacles(c: &mut Picture, pose: &Pose) {
    let w = pose.phase;
    // Stem index, length, downstream lean, exposure.
    let strands = [
        (4, 24, -2., 0.49),
        (10, 39, 2., 0.97),
        (15, 23, 1., 0.47),
        (21, 48, 3., 0.76),
        (26, 31, 4., 0.95),
        (31, 37, 6., 0.53),
        (35, 45, 7., 0.74),
        (39, 26, 8., 0.69),
        (42, 52, 7., 0.98),
        (47, 37, 1., 0.67),
        (54, 34, -4., 0.48),
        (65, 18, -8., 0.39),
        (81, 14, -2., 0.5),
        (96, 11, 3., 0.42),
    ];
    for (i, (k, length, lean, exposure)) in strands.into_iter().enumerate() {
        let n = i as f64;
        let (a, b) = pose.back(k, /*offset*/ -2.72, /*along*/ 0.);
        let thread = |u: f64| {
            let phase = w - 1.24 * u - 0.024 * k as f64;
            let bow = (u * 4.5 - n * 0.42 + phase).sin() + 0.55 * (n * 0.5 + u * 7.5 - phase).sin();
            let pull = 2.7 * (2. * phase - 0.28).cos() + 2. * (phase + 0.25).sin();
            let x = a + ASPECT * (u * (-lean - pull + 2.5 * bow) - 2.3 * (3.7 * u).sin());
            let y = b
                + f64::from(length) * u * (0.94 + 0.06 * (w + n).cos())
                + u * 2.5 * (2. * phase + n * 0.6).sin();
            (x, y)
        };
        let strand: [Point; 15] = std::array::from_fn(|j| thread(j as f64 / 14.));
        c.line(&strand, IRIS, /*stroke*/ 0.57, exposure * 0.59);
        c.line(&strand[..7], ROSE, /*stroke*/ 0.53, exposure * 0.5);

        for j in 1..=(length - 1) / 10 {
            let u = (0.77 + 0.6 * f64::from(j) + 0.21 * (n * 5.22 + f64::from(j)).cos()) * 10.
                / f64::from(length);
            if u > 0.95 {
                continue;
            }
            let (x, y) = thread(u);
            let d = if j % 2 == 1 { -ASPECT } else { ASPECT } * (1.63 + 0.6 * (n + w).cos());
            let tip = (x + d * 0.81, y + 3.2 + (n + w).sin());
            c.line(
                &[(x, y), (x + d, y + 0.94), tip],
                ROSE,
                /*stroke*/ 0.37,
                0.46 * exposure,
            );
            if j % 2 == 1 || i % 3 != 0 {
                let r = 0.52 + 0.29 * (n * 0.6 + f64::from(j)).cos();
                let color = if i % 3 == 0 { GOLD } else { ROSE };
                c.jewel(tip, r, color, 0.85 * exposure);
            }
        }
        let (u, outer, inner) = match i {
            1 => (0.34, 1.30, 0.94),
            4 => (0.51, 1.30, 0.94),
            8 => (0.57, 1.92, 1.3),
            _ => continue,
        };
        let (x, y) = thread(u);
        c.shine((x, y), /*radius*/ 3.6, CORAL, /*alpha*/ 0.28);
        c.jewel((x, y), outer, BLOOD, /*alpha*/ 0.94);
        c.jewel(
            (x + 0.21 * ASPECT, y - 0.38),
            inner,
            CORAL,
            /*alpha*/ 0.97,
        );
        c.jewel(
            (x + 0.5 * ASPECT, y - 0.81),
            /*radius*/ 0.67,
            CREAM,
            /*alpha*/ 0.95,
        );
    }
}

fn siphosome(c: &mut Picture, pose: &Pose) {
    let w = pose.phase;
    let size = |k: usize| 1. - 0.62 * ease((k as f64 - 59.) / 43.);
    // A folded mantle of transparent bracts surrounds the scarlet feeding zone.
    let sheet: [Point; 52] = std::array::from_fn(|i| {
        let k = i.min(51 - i) * 4;
        let side = if i < 26 { 1. } else { -1. };
        pose.back(k, side * 6.88 * size(k), /*along*/ 0.)
    });
    c.polygon(&sheet, [68, 90, 122], /*alpha*/ 0.19);
    for s in [-1., 1.] {
        for k in (2..99).step_by(4) {
            let n = k as f64;
            let r = size(k) * (7.7 + (2.31 * n + 0.35 * s).sin() * 0.71);
            let length = 4.1 + 0.57 * (n + 2. * s + w).sin();
            let p = |u, v| pose.back(k, r * s * v, length * (u + 0.23 * (n * 0.9).sin() * v));
            let outline = [
                p(-0.54, 0.13),
                p(-0.74, 0.46),
                p(-0.69, 0.83),
                p(-0.27, 1.),
                p(0.32, 1.02),
                p(0.78, 0.81),
                p(1., 0.45),
            ];
            c.polygon(&outline, [83, 155, 161], if s > 0. { 0.105 } else { 0.14 });
            let brightness = 0.32 + 0.21 * (0.24 * n + 2. * w + 0.6 * s).cos();
            let color = if s > 0. { ROSE } else { IRIS };
            c.line(
                &outline[1..],
                color,
                /*stroke*/ 0.59,
                brightness * 0.77,
            );
            c.line(
                &outline[2..4],
                RIM,
                /*stroke*/ 0.58,
                0.19 + 0.57 * brightness,
            );
            c.line(
                &[p(-0.1, 0.35), p(0.01, 0.6), p(0.63, 0.76)],
                ROSE,
                /*stroke*/ 0.38,
                /*alpha*/ 0.22,
            );
        }
    }
    let stem: [Point; 26] = std::array::from_fn(|i| {
        let u = i as f64 / 25.;
        pose.back(
            i * 4,
            0.31 * (22. * u + 0.38 * w.sin()).sin(),
            /*along*/ 0.,
        )
    });
    c.line(&stem, BLOOD, /*stroke*/ 2.59, /*alpha*/ 0.83);
    c.line(&stem, CORAL, /*stroke*/ 1.06, /*alpha*/ 0.78);
    let clusters = [
        1, 4, 7, 12, 15, 19, 21, 24, 31, 35, 39, 42, 46, 54, 59, 64, 70, 74, 79, 87, 92, 98,
    ];
    for (i, k) in clusters.into_iter().enumerate() {
        let r = size(k) * (1.65 + 0.57 * (i as f64 * 2.42).cos());
        let amplitude = 0.54 + 0.46 * (i as f64 * 1.4 + 0.67 * w.sin() - w * 2.).cos();
        let u = if matches!(i, 2 | 5 | 9 | 15) {
            2.34
        } else {
            1.
        };
        let p = pose.back(k, -r * 1.17 * u, /*along*/ 0.);
        c.shine(p, 4.15 * size(k), CORAL, 0.105 + 0.11 * amplitude);
        c.line(
            &[pose.back(k, /*offset*/ 0.3, /*along*/ 0.), p],
            BLOOD,
            2.08 * r,
            /*alpha*/ 0.89,
        );
        c.jewel(p, 1.1 * r, [180, 62, 58], /*alpha*/ 0.95);
        c.jewel(
            pose.back(k, -r * 0.54, /*along*/ 0.),
            1.02 * r,
            [220, 64, 51],
            /*alpha*/ 0.98,
        );
        c.jewel(
            pose.back(k, -r * u + 0.46, /*along*/ -0.53),
            0.83 * r,
            CORAL,
            /*alpha*/ 0.96,
        );
        c.jewel(
            pose.back(k, -r * u + 0.8, /*along*/ -0.66),
            0.43 * r,
            GOLD,
            0.5 + amplitude * 0.49,
        );
        if i % 3 == 1 {
            let gem = pose.back(k, 1.33 * size(k), /*along*/ 0.47);
            c.jewel(gem, 1.08 * size(k), ROSE, /*alpha*/ 0.9);
            c.jewel(
                (gem.0 + 0.15 * ASPECT, gem.1 - 0.38),
                /*radius*/ 0.55,
                CREAM,
                /*alpha*/ 0.89,
            );
        }
        if i % 4 == 2 || i == 7 {
            let bead = pose.back(k, -r * 1.46 * u, /*along*/ -0.56);
            c.shine(bead, /*radius*/ 3.52, GOLD, /*alpha*/ 0.185);
            c.jewel(bead, 1.03 * size(k), GOLD, /*alpha*/ 0.94);
            c.jewel(
                (bead.0 + 0.27 * ASPECT, bead.1 - 0.1),
                /*radius*/ 0.51,
                CREAM,
                /*alpha*/ 0.94,
            );
        }
    }
}

pub fn paint(pixels: &mut [u8], t: f64) {
    let c = &mut Picture(pixels);
    let time = t % 9.;
    let pose = Pose::at(time);
    tentacles(c, &pose);
    siphosome(c, &pose);
    // Paint the smallest bells last so their hoods overlap the larger ones.
    for side in [-1., 1.] {
        for i in (0..7).rev() {
            bell(c, &pose, time, side, f64::from(i));
        }
    }
    let head = |d, s| pose.head(d, s);
    let axis: [Point; 14] = std::array::from_fn(|i| {
        let k = i as f64 / 13.;
        head(k * 41., 0.13 * (12. * k + pose.phase * 2.).sin())
    });
    c.line(&axis, BLOOD, /*stroke*/ 1.7, /*alpha*/ 0.74);
    c.line(
        &axis,
        [250, 143, 98],
        /*stroke*/ 0.75,
        /*alpha*/ 0.88,
    );
    for k in 0..7 {
        c.jewel(
            head(3.27 + 6.1 * f64::from(k), 0.),
            /*radius*/ 0.54,
            CREAM,
            /*alpha*/ 0.66,
        );
    }

    // A gold float projects just beyond the last pair.
    c.shine(head(43., 0.), /*radius*/ 3.8, GOLD, /*alpha*/ 0.2);
    c.jewel(
        head(40.6, 0.),
        /*radius*/ 1.96,
        BLOOD,
        /*alpha*/ 0.96,
    );
    c.jewel(
        head(41., 0.7),
        /*radius*/ 1.3,
        CORAL,
        /*alpha*/ 0.95,
    );
    let tip = [head(41., 0.), head(44., 0.36), head(46.8, 0.66)];
    c.line(&tip, GOLD, /*stroke*/ 2.5, /*alpha*/ 0.98);
    c.line(
        &[head(42., 0.63), head(46.3, 1.1)],
        GLINT,
        /*stroke*/ 0.8,
        /*alpha*/ 0.98,
    );
    c.jewel(
        head(46.7, 0.67),
        /*radius*/ 0.85,
        CREAM,
        /*alpha*/ 1.,
    );
}
