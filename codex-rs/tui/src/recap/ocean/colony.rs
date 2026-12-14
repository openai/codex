//! Bargmannia profunda and the drawing primitives shared by both siphonophores.
//! The translucent bells use subpixel coverage and round ties to even when blending.
use super::Color;
use super::HEIGHT;
use super::WIDTH;
use std::f64::consts::TAU;

pub(super) mod curl;

const ASPECT: f64 = 4. / 3.;
type Point = (f64, f64);
struct Picture<'a>(&'a mut [u8]);

fn span(start: f64, end: f64, limit: usize) -> std::ops::Range<usize> {
    // Saturating float-to-usize casts clip negatives.
    start.floor() as usize..(end.ceil() as usize).min(limit)
}

impl Picture<'_> {
    #[inline(never)]
    fn dot(&mut self, x: usize, y: usize, color: Color, alpha: f64) {
        if alpha <= 0. {
            return;
        }
        let i = (y * WIDTH + x) * 3;
        for (slot, src) in self.0[i..i + 3].iter_mut().zip(color) {
            let dest = f64::from(*slot);
            *slot = (dest + (f64::from(src) - dest) * alpha).round_ties_even() as u8;
        }
    }

    #[inline(never)]
    fn polygon(&mut self, path: &[Point], color: Color, alpha: f64) {
        // The curl’s largest polygon has 26 points on each side.
        let mut hits = [0_f64; 52];
        assert!(path.len() <= hits.len());
        let (mut top, mut bottom) = (HEIGHT as f64, 0_f64);
        for &(_, y) in path {
            top = top.min(y);
            bottom = bottom.max(y);
        }
        for row in span(top, bottom, HEIGHT) {
            let scan = row as f64 + 0.5;
            let mut n = 0;
            let (mut x, mut y) = path[path.len() - 1];
            for &(end_x, end_y) in path {
                if (y > scan) != (end_y > scan) {
                    let hit = x + (end_x - x) * ((scan - y) / (end_y - y));
                    let mut i = n;
                    while i > 0 && hits[i - 1] > hit {
                        hits[i] = hits[i - 1];
                        i -= 1;
                    }
                    hits[i] = hit;
                    n += 1;
                }
                (x, y) = (end_x, end_y);
            }
            for &[a, b] in hits[..n].as_chunks::<2>().0 {
                for col in span(a, b, WIDTH) {
                    let coverage = b.min(col as f64 + 1.) - a.max(col as f64);
                    self.dot(col, row, color, alpha * coverage);
                }
            }
        }
    }

    #[inline(never)]
    fn line(&mut self, path: &[Point], color: Color, stroke: f64, alpha: f64) {
        let reach = stroke / 2. + 0.7;
        for &[(x, y), (ex, ey)] in path.array_windows::<2>() {
            let (dx, dy) = (ex - x, ey - y);
            let square = dx * dx + dy * dy;
            let inv = if square == 0. { 0. } else { square.recip() };
            let xs = span(x.min(ex) - reach, x.max(ex) + reach, WIDTH);
            for row in span(y.min(ey) - reach, y.max(ey) + reach, HEIGHT) {
                let py = row as f64 + 0.5 - y;
                for col in xs.clone() {
                    let px = col as f64 + 0.5 - x;
                    let at = ((px * dx + py * dy) * inv).clamp(0., 1.);
                    let dist2 = (px - at * dx).powi(2) + (py - at * dy).powi(2);
                    if dist2 < reach * reach {
                        self.dot(col, row, color, alpha * (reach - dist2.sqrt()).min(1.));
                    }
                }
            }
        }
    }

    #[inline(never)]
    fn ellipse(&mut self, (x, y): Point, (rx, ry): Point, angle: f64, color: Color, alpha: f64) {
        let (sin, cos) = angle.sin_cos();
        let wide = (cos * rx).hypot(sin * ry) + 1.;
        let tall = (sin * rx).hypot(cos * ry) + 1.;
        let edge = rx.min(ry);
        let xs = span(x - wide, x + wide, WIDTH);
        for row in span(y - tall, y + tall, HEIGHT) {
            let dy = row as f64 + 0.5 - y;
            for col in xs.clone() {
                let dx = col as f64 + 0.5 - x;
                let u = (dx * cos + dy * sin) / rx;
                let v = (dy * cos - dx * sin) / ry;
                let distance = (u * u + v * v).sqrt();
                self.dot(
                    col,
                    row,
                    color,
                    alpha * (0.65 + (1. - distance) * edge).min(1.),
                );
            }
        }
    }

    #[inline(never)]
    fn glow(&mut self, (x, y): Point, rx: f64, ry: f64, color: Color, alpha: f64) {
        let xs = span(x - 2. * rx, x + 2. * rx, WIDTH);
        let mut weights = [0_f64; WIDTH];
        let horizontal = &mut weights[..xs.len()];
        for (slot, col) in horizontal.iter_mut().zip(xs.clone()) {
            *slot = (-((col as f64 + 0.5 - x) / rx).powi(2)).exp();
        }
        for row in span(y - 2. * ry, y + 2. * ry, HEIGHT) {
            let vertical = alpha * (-((row as f64 + 0.5 - y) / ry).powi(2)).exp();
            for (col, &w) in xs.clone().zip(horizontal.iter()) {
                self.dot(col, row, color, vertical * w);
            }
        }
    }

    fn jewel(&mut self, center: Point, radius: f64, color: Color, alpha: f64) {
        self.ellipse(
            center,
            (radius * ASPECT, radius),
            /*angle*/ 0.,
            color,
            alpha,
        );
    }

    fn shine(&mut self, center: Point, radius: f64, color: Color, alpha: f64) {
        self.glow(center, radius * ASPECT, radius, color, alpha);
    }
}

const INK: Color = [8, 29, 50];
const SEA: Color = [65, 158, 161];
const JADE: Color = [123, 220, 190];
const OPAL: Color = [192, 251, 224];
const FOAM: Color = [244, 254, 223];
const COBALT: Color = [104, 148, 209];
const HONEY: Color = [255, 185, 101];
const PALE: Color = [255, 232, 164];

// Onset in seconds, strength, and steering bias. Two runs separated by a coast.
const STROKES: [(f64, f64, f64); 8] = [
    (0.55, 0.48, -1.),
    (1.37, 0.96, 0.15),
    (2.18, 0.79, 0.2),
    (3.01, 0.45, 1.),
    (4.87, 0.54, 1.),
    (5.72, 1., -0.12),
    (6.63, 0.84, -0.35),
    (7.57, 0.45, -0.7),
];

fn ease(t: f64) -> f64 {
    let t = t.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn wave(t: f64) -> f64 {
    (TAU * t / 9.).sin()
}

// Walk the stem in both directions from the pivot, preserving length through a turn.
// Distances are row heights. Convert to 3:4 pixels only when sampling the curve.
fn posture(t: f64) -> impl Fn(f64, f64) -> Point {
    const START: i32 = -8;
    const END: i32 = 124;
    const PIVOT: i32 = 34;
    let index = |s| (s - START) as usize;
    let mut path = [(0., 0.); (END - START + 1) as usize];
    let mut run = 0.;
    for (onset, power, _) in STROKES {
        let age = t - onset;
        run += power * (0.56 * ease(age / 0.61) + 0.44 * ease(age / 1.38) - t / 9.);
    }
    path[index(PIVOT)] = (
        259. / ASPECT + 8.9 * run + 2.6 * wave(t - 1.),
        55. - 10.8 * run + 1.3 * wave(t + 1.),
    );
    let heading = move |s: f64| {
        let soft = ((s - 66.) / 49.).max(0.);
        let lag = s * 0.009 + 1.20 * soft;
        0.635
            + 0.139 * wave(t - lag - 1.6)
            + 0.032 * wave(2. * (t - lag) - 0.6)
            + 0.083 * (s * 0.057 - 0.56).sin()
            + soft * (0.39 * wave(2. * t - 10. * soft) + 0.22 * (5. * soft + 0.9).sin())
    };
    for step in [1, -1] {
        let sign = f64::from(step);
        let mut s = PIVOT + step;
        while (START..=END).contains(&s) {
            let (x, y) = path[index(s - step)];
            let (sin, cos) = heading(f64::from(s) - sign / 2.).sin_cos();
            path[index(s)] = (x - sign * sin, y + sign * cos);
            s += step;
        }
    }
    move |s, off| {
        let i = index(s.floor() as i32);
        let f = s - s.floor();
        let (sin, cos) = heading(s).sin_cos();
        let (x, y) = path[i];
        let (u, v) = path[i + 1];
        (
            ASPECT * (x + (u - x) * f + off * cos),
            y + (v - y) * f + off * sin,
        )
    }
}

// Draw reflections last to keep them visible through overlapping chambers.
struct Glint {
    center: Point,
    arc: [Point; 3],
    alpha: f64,
}

fn bell(
    c: &mut Picture,
    along: &impl Fn(f64, f64) -> Point,
    t: f64,
    side: f64,
    rank: usize,
    light: f64,
) -> Glint {
    // Interleaved attachment points and scale of each pair, from float to tail.
    const PAIRS: [(f64, f64, f64); 6] = [
        (0., -2., 0.61),
        (7., 3., 0.71),
        (17., 11.8, 0.82),
        (29., 22.8, 0.94),
        (44.5, 36.2, 1.01),
        (64., 54., 1.07),
    ];
    let (back, front, size) = PAIRS[rank];
    let far = side < 0.;
    let s = if far { back } else { front };
    let i = rank as f64;
    let refill = 0.37 + 0.018 * i + 0.025 * side;
    let mut squeeze = 0.;
    for (onset, power, bias) in STROKES {
        let age = t - onset - 0.033 * i - 0.042 * bias * side;
        let pinch = ease(age / 0.26) * (1. - ease((age - 0.29) / refill));
        squeeze += pinch * power * (1. - 0.48 * (side * bias).max(0.));
    }
    let rocking = wave(t + 0.34 - i * 0.33);
    let shine = light * if far { 0.91 } else { 1. } * (0.90 + 0.1 * wave(t + 0.8 * i));
    let breadth = if far { 1.15 } else { 1.08 } + 0.045 * rocking * side;

    // Keep the shoulder full while the cavity contracts around the water column.
    let project = |x: f64, y: f64, (neck, taper): Point| {
        let depth = ease(y / 17.);
        let axis = 4.4 + 0.35 * y;
        let pinch = squeeze * (neck + taper * depth);
        let off = x - (x - axis) * pinch - depth * (0.82 * squeeze + 0.38 * rocking * side);
        along(
            s + size * (y + 0.62 * depth * squeeze),
            side * size * breadth * off,
        )
    };
    let p = |x, y| project(x, y, (0.08, 0.28));
    let q = |x, y| project(x, y, (0.47, 0.14));
    let hull = [
        p(0.1, 1.1),
        p(2.6, -0.3),
        p(5.5, -0.75),
        p(9.4, 0.15),
        p(13.2, 2.7),
        p(15.6, 6.6),
        p(16.6, 10.1),
        p(16.6, 14.0),
        p(15.9, 17.4),
        p(16.6, 18.9),
        p(15.6, 20.5),
        p(12.8, 22.2),
        p(9.9, 23.),
        p(6.4, 20.4),
        p(4.2, 16.7),
        p(1.9, 11.),
        p(0.6, 5.4),
        p(0.1, 1.1),
    ];
    let upper = &hull[..10];
    let base = &hull[9..13];
    let inner: [Point; 6] = std::array::from_fn(|j| hull[17 - j]);
    let rib = [
        p(1.4, 1.1),
        p(4.7, 1.3),
        p(7.1, 4.3),
        p(9., 8.6),
        p(10.6, 14.),
        p(12.2, 18.8),
        p(13.4, 21.8),
    ];
    let well = [
        q(10.2, 22.5),
        q(7.1, 19.7),
        q(4.6, 14.6),
        q(3.4, 10.),
        q(3.8, 6.6),
        q(5.5, 4.3),
        q(7.2, 4.1),
        q(10.6, 5.7),
        q(13.6, 10.),
        q(14.4, 15.7),
        q(15.2, 19.4),
    ];
    let mut shoulder = [(0., 0.); 17];
    shoulder[..10].copy_from_slice(upper);
    shoulder[10..].copy_from_slice(&rib);
    shoulder[10..].reverse();
    let glass = if far { [48, 112, 158] } else { [41, 142, 147] };
    c.glow(p(7., 7.), 10. * size, 8. * size, SEA, shine * 0.14);
    c.polygon(&hull, glass, shine * 0.53);
    c.polygon(&shoulder, [78, 178, 167], shine * 0.29);
    c.polygon(&well, INK, shine * (0.71 + 0.16 * squeeze));
    c.line(&well[..7], COBALT, /*stroke*/ 0.62, shine * 0.55);
    c.line(&well[6..], SEA, /*stroke*/ 0.58, shine * 0.61);
    c.line(
        &rib[1..6],
        if far { COBALT } else { JADE },
        /*stroke*/ 0.53,
        shine * (0.27 + 0.19 * squeeze),
    );
    c.line(&inner, SEA, /*stroke*/ 0.74, shine * 0.48);
    c.line(
        upper,
        if far { [129, 208, 215] } else { JADE },
        /*stroke*/ 1.15,
        shine * 0.95,
    );
    c.line(
        &upper[3..6],
        OPAL,
        /*stroke*/ 0.97,
        shine * (0.57 + 0.34 * wave(t + i + side)),
    );
    c.line(
        &[p(6.1, 1.5), p(9.3, 2.), p(12.2, 4.5), p(14.5, 8.3)],
        OPAL,
        /*stroke*/ 0.46,
        shine * 0.34,
    );

    // Rear opening and its double rim.
    c.line(base, [6, 24, 40], /*stroke*/ 2.36, shine * 0.86);
    c.line(base, JADE, /*stroke*/ 0.73, shine * 0.75);
    c.line(
        &[p(10.1, 20.5), p(12.2, 20.), p(14.8, 18.3), p(15.6, 17.2)],
        SEA,
        /*stroke*/ 0.57,
        shine * 0.79,
    );
    c.line(
        &[p(4.4, 11.), p(5.8, 15.8), p(8.4, 19.)],
        OPAL,
        /*stroke*/ 0.44,
        shine * 0.31,
    );
    c.line(
        &[p(11.8, 22.5), p(14.2, 21.7)],
        OPAL,
        /*stroke*/ 0.54,
        shine * (0.52 + 0.42 * squeeze),
    );

    let sun = wave(2. * t - 1.16 * i + side * 1.2);
    let spec = 0.5 + 0.5 * sun;
    c.glow(
        p(10., 11.),
        /*rx*/ 5.1,
        /*ry*/ 3.7,
        [118, 144, 217],
        0.17 * shine * spec,
    );
    c.line(
        &[
            p(8.3 + 0.6 * sun, 8.4 + 2.1 * sun),
            p(9.3 + 0.6 * sun, 10. + 2.1 * sun),
        ],
        [170, 207, 255],
        /*stroke*/ 0.83,
        shine * (0.16 + 0.83 * spec),
    );
    c.ellipse(
        p(11.4, 12. + sun),
        (0.84, 0.62),
        /*angle*/ 0.,
        OPAL,
        shine * (0.19 + 0.54 * spec),
    );

    let dim = (rank + usize::from(!far)) % 3 == 1;
    Glint {
        center: p(9.4, 0.25),
        arc: [p(7.4, -0.31), p(9.4, 0.15), p(11.5, 1.51)],
        alpha: (0.70 + 0.26 * spec + 0.04 * squeeze) * if dim { 0.28 } else { 1. },
    }
}

fn trailing(c: &mut Picture, along: &impl Fn(f64, f64) -> Point, t: f64, light: f64) {
    let mut thread = [(0., 0.); 20];
    for (j, point) in thread.iter_mut().enumerate() {
        let i = j as f64;
        let s = 67. + i * 2.52;
        let tip = i / 19.;
        let curl = 0.54 * (0.77 * i + 1.42 * wave(t)).sin();
        *point = along(s, 0.42 * curl);
        for (dir, color, tuft_at) in [(-1., JADE, 5), (1., COBALT, 2)] {
            let swing = wave(2. * t - tip * 5.25 + 0.38 * dir);
            let h = (0.84 - 0.44 * tip) * (1.08 + 0.36 * (i * 4.2 + dir).sin());
            let w = dir * (4.8 + 1.4 * swing) * h;
            let fan = [
                *point,
                along(s + 1.1, w * 0.65),
                along(s + 3.6, w),
                along(s + 5.7 + swing, w * 0.57 + curl),
            ];
            c.polygon(&fan, SEA, 0.15 * h * light);
            c.line(&fan, color, /*stroke*/ 0.44, (0.10 + 0.28 * h) * light);
            c.ellipse(
                fan[1],
                (1.05 * h, 0.75 * h),
                /*angle*/ 0.,
                OPAL,
                light * 0.74,
            );
            if j % 6 == tuft_at {
                let tuft = [
                    fan[1],
                    along(s + 3.8, w * 1.21),
                    along(s + 6.6, w * 1.36 + swing),
                    along(s + 8.7, w * 1.34 + 1.65 * swing),
                ];
                c.line(&tuft, JADE, /*stroke*/ 0.54, 0.45 * light);
            }
        }
    }
    c.line(&thread[..14], SEA, /*stroke*/ 1.55, 0.35 * light);
    c.line(&thread, OPAL, /*stroke*/ 0.51, 0.47 * light);
    // Feeding zooids sit just below the last pair of bells.
    for (s, off, r) in [(65.2, 1.25, 1.32), (69.8, -0.7, 1.74), (72.7, 1.6, 0.79)] {
        let pt = along(s, off);
        c.glow(pt, r * 3.7, r * 2.9, [255, 152, 57], /*alpha*/ 0.30);
        c.ellipse(
            pt,
            (r * 1.23, r * 1.26),
            /*angle*/ 0.58,
            HONEY,
            /*alpha*/ 0.98,
        );
        c.ellipse(
            along(s - 0.42, off - 0.38),
            (r * 0.76, r * 0.71),
            /*angle*/ 0.,
            PALE,
            /*alpha*/ 0.99,
        );
        c.ellipse(
            along(s - 0.65, off - 0.5),
            (0.69, 0.61),
            /*angle*/ 0.,
            FOAM,
            /*alpha*/ 0.92,
        );
    }
}

pub(super) fn paint(pixels: &mut [u8], t: f64) {
    let c = &mut Picture(pixels);
    let along = posture(t);
    let sun = ease(t / 1.32) * ease((9. - t) / 1.27);
    let light = 0.24 + 0.76 * sun;
    let far: [Glint; 6] =
        std::array::from_fn(|j| bell(c, &along, t, /*side*/ -1., 5 - j, light));
    let stem: [Point; 35] = std::array::from_fn(|j| along(2. * j as f64, 0.));
    c.line(&stem, SEA, /*stroke*/ 2.2, 0.38 * light);
    c.line(&stem, OPAL, /*stroke*/ 0.74, 0.76 * light);
    let near: [Glint; 6] =
        std::array::from_fn(|j| bell(c, &along, t, /*side*/ 1., 5 - j, light));
    for Glint { center, arc, alpha } in far.into_iter().chain(near) {
        c.glow(
            center,
            /*rx*/ 5.8,
            /*ry*/ 4.6,
            [255, 158, 69],
            alpha * 0.36,
        );
        c.line(&arc, HONEY, /*stroke*/ 1.17, alpha);
        c.ellipse(arc[1], (1.04, 0.82), /*angle*/ 0., PALE, alpha);
    }
    trailing(c, &along, t, light);

    let float = [
        along(3., 0.),
        along(0.2, 0.),
        along(-1.04, -1.7),
        along(-1.61, -4.1),
    ];
    c.glow(
        float[2],
        /*rx*/ 8.8,
        /*ry*/ 6.6,
        JADE,
        0.32 * light,
    );
    c.line(&float, JADE, /*stroke*/ 2.05, light * 0.94);
    c.line(&float[1..], FOAM, /*stroke*/ 1.01, /*alpha*/ 0.92);
    c.ellipse(
        float[2],
        (1.88, 1.06),
        /*angle*/ 0.68,
        FOAM,
        /*alpha*/ 0.97,
    );
}
