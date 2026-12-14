//! Deep Ocean software renderer. Poses depend on the film clock so slow terminals can skip frames.
use super::film::Scene;

mod colony;
mod jelly;
mod rays;

pub(super) const WIDTH: usize = 320;
pub(super) const HEIGHT: usize = 144;
type Point = (f32, f32);
type Color = [u8; 3];
struct Canvas(Vec<u8>);

impl Canvas {
    fn dot(&mut self, x: i32, y: i32, color: Color, alpha: f32) {
        if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
            return;
        }
        let pos = (y as usize * WIDTH + x as usize) * 3;
        for (dest, src) in self.0[pos..pos + 3].iter_mut().zip(color) {
            *dest = (f32::from(*dest) + (f32::from(src) - f32::from(*dest)) * alpha) as u8;
        }
    }

    fn glow(&mut self, (x, y): Point, r: f32, color: Color, alpha: f32) {
        for row in (y - r).floor() as i32..=(y + r) as i32 {
            for col in (x - r).floor() as i32..=(x + r) as i32 {
                let d = ((col as f32 - x).powi(2) + (row as f32 - y).powi(2)) / (r * r);
                if d < 1. {
                    self.dot(col, row, color, alpha * (1. - d).powi(2));
                }
            }
        }
    }

    fn line(&mut self, path: &[Point], color: Color, alpha: f32) {
        for pair in path.windows(2) {
            let (x, y) = pair[0];
            let (dx, dy) = (pair[1].0 - x, pair[1].1 - y);
            let steps = dx.abs().max(dy.abs()).ceil() as usize;
            for i in 0..steps {
                let u = i as f32 / steps as f32;
                self.glow((x + dx * u, y + dy * u), /*r*/ 1.17, color, alpha);
            }
        }
    }

    fn fill(&mut self, points: &[Point], color: Color, alpha: f32) {
        let mut hits = Vec::new();
        for y in 0..HEIGHT {
            let row = y as f32 + 0.5;
            hits.clear();
            for (&(x1, y1), &(x2, y2)) in points.iter().zip(points.iter().cycle().skip(1)) {
                if (y1 > row) != (y2 > row) {
                    hits.push(x1 + (x2 - x1) * (row - y1) / (y2 - y1));
                }
            }
            hits.sort_unstable_by(f32::total_cmp);
            for pair in hits.as_chunks::<2>().0 {
                for x in pair[0].round() as i32..pair[1].round() as i32 {
                    self.dot(x, y as i32, color, alpha);
                }
            }
        }
    }
}

fn bezier(handles: &[Point]) -> Vec<Point> {
    let mut path = vec![handles[0]];
    for p in handles.windows(4).step_by(3) {
        for i in 1..=10 {
            let t = i as f32 / 10.;
            let u = 1. - t;
            let weights = [u * u * u, 3. * u * u * t, 3. * u * t * t, t * t * t];
            let mut point = (0., 0.);
            for (&(x, y), w) in p.iter().zip(weights) {
                point.0 += x * w;
                point.1 += y * w;
            }
            path.push(point);
        }
    }
    path
}

pub(super) fn render(scene: Scene, t: f32, progress: f32) -> Vec<u8> {
    let mut canvas = Canvas(vec![0; WIDTH * HEIGHT * 3]);
    let sun = match scene {
        Scene::Opening | Scene::Rays | Scene::Farewell => 1.,
        Scene::Colony | Scene::Curl => 0.27,
        Scene::Bells | Scene::Model => 0.13,
    };
    for (row, line) in canvas
        .0
        .as_chunks_mut::<{ WIDTH * 3 }>()
        .0
        .iter_mut()
        .enumerate()
    {
        let y = row as f32;
        let ambient = (-y / 81.).exp();
        for (col, pixel) in line.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x = col as f32;
            let u = (x - 188.) / (73. + 1.14 * y);
            let beam = (21. * u + 0.47 * t + (8. * u - t * 0.3).sin())
                .cos()
                .max(0.)
                .powi(5);
            let wave =
                (x * 0.09 + y * 0.68 + t * 0.77 + 1.4 * (x * 0.046 - y * 0.2 - t * 0.35).sin())
                    .sin();
            let glow = (-u * u * 0.9).exp();
            let light = sun
                * ambient
                * (0.44 + 0.56 * glow + beam * 0.44 + wave.max(0.) * (-y / 12.).exp());
            pixel.copy_from_slice(&[
                (3. + 44. * light) as u8,
                (13. + 113. * light) as u8,
                (26. + 93. * light + ambient * 13.) as u8,
            ]);
        }
    }
    match scene {
        Scene::Rays => rays::paint(&mut canvas, t),
        Scene::Bells => {
            for (i, (x, y, r)) in [
                (300., 24., 10.),
                (288., 43., 15.),
                (269., 55., 21.),
                (240., 74., 25.),
                (268., 99., 49.),
            ]
            .into_iter()
            .enumerate()
            {
                let clock = t + i as f32 * 1.44;
                jelly::paint(
                    &mut canvas,
                    (x - 26. * progress, y - 26. * progress + 1.7 * clock.sin()),
                    r,
                    clock,
                    0.27 + 0.18 * i as f32,
                );
            }
        }
        Scene::Model => jelly::paint(
            &mut canvas,
            (237. + 4. * t.sin(), 67. - 9. * progress),
            /*r*/ 55.,
            t,
            /*light*/ 1.,
        ),
        Scene::Colony => colony::paint(&mut canvas.0, f64::from(t)),
        Scene::Curl => colony::curl::paint(&mut canvas.0, f64::from(t)),
        // The display adds the blossom after the particles, at the output resolution.
        Scene::Opening | Scene::Farewell => {}
    }
    let mut seed = 61317u32;
    let mut rand = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed as f32 / u32::MAX as f32
    };
    for _ in 0..138 {
        let depth = rand();
        let pos = (
            (rand() * 320. + t * (1. + depth * 5.)) % 320.,
            (rand() * 144. + t * depth * 2.) % 144.,
        );
        canvas.glow(pos, 0.7 + depth, [156, 207, 203], 0.18 + 0.5 * depth);
    }
    for row in canvas.0.as_chunks_mut::<{ WIDTH * 3 }>().0 {
        for (i, channel) in row.iter_mut().enumerate().take(570) {
            *channel = (f32::from(*channel)
                * (0.2 + 0.8 * ((i as f32 - 240.) / 330.).clamp(0., 1.)))
                as u8;
        }
    }
    canvas.0
}
