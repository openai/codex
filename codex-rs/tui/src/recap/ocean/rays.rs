//! Mantas on the opening and year cards. Each pose uses the local scene clock.
use super::Canvas;
use super::Color;
use super::Point;
use super::bezier;

// The eye is below and a little ahead. Coordinates are in hundredths
// of a half span, positive aft and towards the belly.
struct Pose {
    center: Point,
    span: f32,
    yaw: Point,
    roll: Point,
    pitch: Point,
    phase: f32,
}

impl Pose {
    fn project(&self, (x, y): Point) -> Point {
        let r = (x.abs() - 17.).max(0.);
        // A shallow travelling bend. The inner fin reverses before the tip.
        // Ease the last few degrees so the open wing carries into a glide.
        let wave = (self.phase - 0.0062 * (r + y)).sin();
        let sweep = (0.055 + 0.0024 * r) * wave * (1.24 - 0.24 * wave * wave);
        let (s, c) = sweep.sin_cos();
        let l = x + x.signum() * r * (c - 1.);
        let belly = r * s;
        let (roll, flat) = self.roll;
        let a = flat * l - roll * belly;
        let b = flat * belly + roll * l;
        let (tilt, forward) = self.pitch;
        let depth = b * forward - y * tilt;
        let aft = y * forward + b * tilt;
        let w = self.span / (100. - 0.163 * depth);
        let (sin, cos) = self.yaw;
        (
            self.center.0 + w * (a * cos - aft * sin),
            self.center.1 + w * 0.75 * (aft * cos + a * sin),
        )
    }

    fn path(&self, hand: f32, shape: &[Point]) -> Vec<Point> {
        shape
            .iter()
            .map(|&(x, y)| self.project((x * hand, y)))
            .collect()
    }
}

pub(super) fn paint(c: &mut Canvas, t: f32) {
    let rim = bezier(&[
        (0., -42.),
        (4., -42.),
        (8., -42.),
        (10., -45.),
        (13., -51.),
        (10., -62.),
        (15., -62.),
        (20., -61.),
        (16., -42.),
        (20., -37.),
        (36., -29.),
        (97., -6.),
        (100., 17.),
        (69., 6.),
        (40., 16.),
        (10., 42.),
        (10., 49.),
        (5., 53.),
        (0., 51.),
    ]);

    // Soft trailing shadows wrap the outer third of each fin.
    let plane = bezier(&[
        (0., -40.),
        (9., -40.),
        (15., -35.),
        (21., -34.),
        (48., -23.),
        (79., -7.),
        (93., 11.),
        (47., -2.),
        (19., 21.),
        (0., 44.),
    ]);
    let stripe = bezier(&[
        (12., -32.),
        (38., -23.),
        (71., -8.),
        (80., 4.),
        (47., -11.),
        (23., -13.),
        (17., 11.),
        (20., -18.),
        (25., -20.),
        (12., -32.),
    ]);
    // Constant courses in the original 100 × 60 drawing plane.
    for (x, y, size, speed, heading, roll, offset) in [
        (201., 26., 15., 0.57, -53_f32, 2_f32, 3.35),
        (272., 121., 21., 0.82, -52., -3., 1.8),
        (261., 71., 65., 1.16, -54., -5., -0.25),
    ] {
        let near = size > 40.;
        let phase = t * 0.99 + offset;
        let yaw = heading.to_radians().sin_cos();
        let p = Pose {
            center: (x + 3.2 * speed * yaw.0 * t, y - 2.4 * speed * yaw.1 * t),
            span: size,
            yaw,
            roll: roll.to_radians().sin_cos(),
            pitch: 0.51_f32.sin_cos(),
            phase,
        };
        let ink: Color = if near {
            [5, 29, 43]
        } else if y > 70. {
            [4, 20, 32]
        } else {
            [16, 53, 65]
        };
        let tail = bezier(&[
            (0., 41.),
            (1., 76.),
            (-4., 100.),
            (3. + 4. * (0.74 * t + offset - 1.2).sin(), 122.),
        ]);
        c.line(
            &p.path(/*hand*/ 1., &tail),
            if near { [3, 17, 30] } else { ink },
            /*alpha*/ 1.,
        );
        for hand in [-1., 1.] {
            let silhouette = p.path(hand, &rim);
            c.fill(&silhouette, ink, /*alpha*/ 1.);
            c.line(&silhouette, ink, /*alpha*/ 0.85);
            if !near {
                continue;
            }
            let lit = 0.79 - 0.046 * hand - 0.032 * (phase - 0.57).sin();
            c.fill(&p.path(hand, &plane), [68, 132, 139], lit);
            c.fill(&p.path(hand, &stripe), [102, 173, 169], 0.56 * lit);
            c.line(&silhouette[25..39], [98, 162, 165], 0.74 * lit);
            c.line(
                &p.path(
                    hand,
                    &[
                        (14., -59.),
                        (13., -48.),
                        (10., -43.),
                        (14.5, -47.),
                        (15.5, -58.),
                    ],
                ),
                [126, 188, 177],
                lit,
            );
            for i in 0..5 {
                let k = i as f32;
                let q = -23. + 5.9 * k;
                c.line(
                    &p.path(
                        hand,
                        &[
                            (9. - 0.7 * k, q),
                            (15. - 0.8 * k, q - 0.7),
                            (21. - 1.14 * k, q + 1.),
                        ],
                    ),
                    ink,
                    /*alpha*/ 0.61,
                );
            }
        }
        if near {
            // Uneven ventral pigmentation. These marks travel with the wing.
            for (x, y, r) in [
                (-1., -6., 4.),
                (-3., -12., 1.9),
                (1., -17., 1.7),
                (4., 10., 3.),
                (-2., 14., 3.),
                (-10., 16., 1.7),
                (-22., 8., 4.2),
                (-33., 4., 2.),
                (-41., 0., 3.0),
                (-47., 4., 1.8),
                (19., 11., 2.),
                (25., 5., 4.),
                (33., 6., 1.9),
                (39., 1., 3.),
                (45., 0., 2.),
            ] {
                c.fill(
                    &p.path(
                        /*hand*/ 1.,
                        &[
                            (x - r, y),
                            (x - 0.35 * r, y - r),
                            (x + r, y - 0.6 * r),
                            (x + 0.7 * r, y + r),
                            (x - 0.6 * r, y + 0.9 * r),
                        ],
                    ),
                    ink,
                    /*alpha*/ 1.,
                );
            }
        }
    }
}
