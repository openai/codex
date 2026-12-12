//! Blossom dots land in a moving starfield. The foreground turns into the model number
//! in the screen plane while the camera glides over the curved horizon.

use std::f64::consts::FRAC_PI_2;
use std::f64::consts::TAU;
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Style;

use crate::empty_state_animation::EmptyStateAnimation;
use crate::terminal_palette;
use crate::terminal_palette::StdoutColorLevel;
use crate::terminal_palette::indexed_color;

pub(super) const WIDTH: u16 = 60;
pub(super) const HEIGHT: u16 = 15;
const STAR: usize = 41;
const DRIFT: f64 = 4.4;
const TURN: f64 = 3.0;
const MORPH: f64 = 1.9;
const BITS: [u8; 8] = [1, 8, 2, 16, 4, 32, 64, 128];

fn noise(mut seed: u32) -> f64 {
    seed = (seed ^ (seed >> 16)).wrapping_mul(0x45d9f3b);
    seed = (seed ^ (seed >> 16)).wrapping_mul(0x45d9f3b);
    f64::from(seed ^ (seed >> 16)) / 4_294_967_296.0
}

fn palette() -> [Style; STAR + 1] {
    let level = terminal_palette::effective_stdout_color_level();
    let light = terminal_palette::default_bg().is_some_and(crate::color::is_light);
    let base = Style::default().fg(Color::Reset);
    std::array::from_fn(|i| match level {
        _ if i == STAR => base.bold(),
        StdoutColorLevel::Ansi16 | StdoutColorLevel::Unknown if i > 30 => base.bold(),
        StdoutColorLevel::Ansi16 => base.fg(Color::Cyan),
        StdoutColorLevel::Unknown => base.dim(),
        StdoutColorLevel::Ansi256 if light => base.fg(indexed_color(if i < 29 { 25 } else { 17 })),
        StdoutColorLevel::Ansi256 => {
            // Fixed xterm blues for the RGB ramp below, without a color search per frame.
            const DARK: [u8; STAR] = [
                63, 63, 27, 27, 27, 27, 27, 27, 27, 69, 69, 69, 69, 33, 33, 69, 68, 68, 68, 68, 75,
                75, 75, 75, 75, 75, 75, 117, 117, 117, 117, 117, 117, 117, 117, 116, 116, 116, 116,
                159, 159,
            ];
            base.fg(indexed_color(DARK[i]))
        }
        StdoutColorLevel::TrueColor => {
            let t = i as f64 / 30.0;
            let (r, g, b) = if light {
                (24.0, 100.0 - 55.0 * t, 170.0 - 45.0 * t)
            } else {
                (35.0 + 90.0 * t, 75.0 + 130.0 * t, 240.0)
            };
            base.fg(terminal_palette::rgb_color((r as u8, g as u8, b as u8)))
        }
    })
}

// A long vertical pair, shorter side rays and four fine diagonal spikes.
fn star(a: f64, b: f64, radius: f64) -> bool {
    let r = a.hypot(b) / radius;
    let ray = a.abs().min((0.5 * a.abs() - 0.866 * b.abs()).abs());
    (r < 0.70 && ray < 0.52 + radius * 0.25 * (1.0 - r).powi(4))
        || (r < 1.23 && a.abs() < 0.56 + 0.95 * (1.23 - r).powi(4))
        || (r < 0.85 && b.abs() < 0.58)
}

// Ten 16×21 digits followed by a five-dot-wide decimal point.
// Each digit occupies eight Braille cells, then one space. Leave two dots between glyphs.
const DIGITS: [&str; 6] = [
    "⠀⣴⣾⡿⢿⣷⣦⠀ ⠀⠀⣀⣴⣿⣷⠀⠀ ⠀⣴⣾⡿⢿⣷⣦⡀ ⢀⣴⣾⠿⠿⣷⣦⡀ ⠀⠀⠀⢀⣾⣿⡆⠀ ⠀⣿⣿⣿⣿⣿⣿⠀ ⠀⢠⣶⡿⠿⣿⣦⡀ ⠰⣿⣿⣿⣿⣿⣿⣷ ⠀⣴⣾⡿⢿⣷⣦⠀ ⢀⣴⣾⠿⠿⣷⣦⠀ ⠀⠀⠀",
    "⣼⣿⠃⠀⠀⠘⣿⣧ ⠀⠘⠿⠋⣿⣿⠀⠀ ⠸⠿⠁⠀⠀⠈⣿⡇ ⠘⠛⠁⠀⠀⢈⣿⡇ ⠀⠀⣠⣿⠿⣿⡇⠀ ⢠⣿⣇⣀⣀⡀⠀⠀ ⢠⣿⠏⢀⣀⠈⠉⠁ ⠀⠀⠀⠀⠀⣸⣿⠃ ⠸⣿⡇⠀⠀⢸⣿⡇ ⢸⣿⠀⠀⠀⠈⣿⡇ ⠀⠀⠀",
    "⣿⡏⠀⠀⠀⠀⢹⣿ ⠀⠀⠀⠀⣿⣿⠀⠀ ⠀⠀⠀⠀⣠⣾⡿⠃ ⠀⠀⠀⣶⣿⣿⣿⡁ ⠀⣴⣿⠋⠀⣿⡇⠀ ⢸⣿⡿⠟⠻⢿⣷⡄ ⢸⣿⣶⠿⠿⢿⣶⡀ ⠀⠀⠀⠀⣰⣿⠃⠀ ⢀⣽⣿⣿⣿⣿⣯⡀ ⠘⣿⣦⣤⣤⣾⣿⡇ ⠀⠀⠀",
    "⢿⣿⡀⠀⠀⢀⣿⡿ ⠀⠀⠀⠀⣿⣿⠀⠀ ⠀⠀⣠⣾⡿⠋⠀⠀ ⢀⣀⠀⠀⠀⠈⣿⣷ ⣾⣿⣷⣶⣶⣿⣷⣶ ⢀⣀⠀⠀⠀⠀⣿⣷ ⢸⣿⠁⠀⠀⠀⣿⡇ ⠀⠀⠀⣰⣿⠏⠀⠀ ⣾⣿⠁⠀⠀⠈⣿⣷ ⠀⠀⠉⠛⠋⢠⣿⠇ ⠀⠀⠀",
    "⠈⢿⣷⣦⣴⣾⡿⠁ ⠀⠀⠀⠀⣿⣿⠀⠀ ⢰⣿⣿⣯⣤⣤⣤⡄ ⠘⢿⣷⣤⣤⣶⡿⠃ ⠀⠉⠉⠉⠉⣿⡏⠁ ⠘⢿⣷⣦⣴⣾⡿⠃ ⠈⢿⣷⣤⣤⣶⡿⠃ ⠀⠀⣰⣿⠏⠀⠀⠀ ⠘⢿⣷⣤⣤⣶⡿⠃ ⠘⢿⣷⣤⣴⣿⠏⠀ ⣾⣿⡆",
    "⠀⠀⠈⠉⠉⠁⠀⠀ ⠀⠀⠀⠀⠉⠉⠀⠀ ⠈⠉⠉⠉⠉⠉⠉⠁ ⠀⠀⠈⠉⠉⠉⠀⠀ ⠀⠀⠀⠀⠀⠉⠁⠀ ⠀⠀⠈⠉⠉⠁⠀⠀ ⠀⠀⠈⠉⠉⠁⠀⠀ ⠀⠀⠈⠉⠀⠀⠀⠀ ⠀⠀⠈⠉⠉⠉⠀⠀ ⠀⠀⠉⠉⠉⠀⠀⠀ ⠈⠉⠀",
];

fn glyphs(model: &str) -> Option<[usize; 3]> {
    let (version, _) = model.strip_prefix("gpt-")?.split_once('-')?;
    let [left, b'.', right] = *version.as_bytes() else {
        return None;
    };
    let digit = |b: u8| char::from(b).to_digit(10).map(|n| n as usize);
    Some([digit(left)?, 10, digit(right)?])
}

fn turn(angle: f64) -> impl Fn(f64, f64) -> [f64; 2] {
    let (s, c) = angle.sin_cos();
    move |u, v| [c * u + s * v, c * v - s * u]
}

type Mark = [[u8; WIDTH as usize]; HEIGHT as usize];

fn mark(area: Rect, radius: f64, digits: Option<[usize; 3]>, remaining: f64, angle: f64) -> Mark {
    let rotate = turn(angle);
    let size = 1.0 - 0.37 * angle.sin();
    let mut mask = [[0; WIDTH as usize]; HEIGHT as usize];
    let cy = (f64::from(area.height) * 1.12).round() as i32;
    let mut plot = |u: f64, v: f64| {
        let [x, y] = rotate(u, v).map(|n| n.round() as i32);
        let (x, y) = (x + i32::from(area.width), y + cy);
        if x >= 0 && x < 2 * i32::from(area.width) && y >= 0 && y < 4 * i32::from(area.height) {
            mask[y as usize / 4][x as usize / 2] |= BITS[(y % 4 * 2 + x % 2) as usize];
        }
    };
    let mut ends = Vec::new();
    if let Some(digits) = digits {
        for (glyph, left) in digits.into_iter().zip([-20, -2, 5]) {
            for (y, row) in DIGITS.iter().enumerate() {
                for (x, cell) in row.chars().skip(9 * glyph).take(8).enumerate() {
                    let bits = (cell as u32 - 0x2800) as u8;
                    for [u, v] in unpack(x as u16, y as u16, bits) {
                        let point = [left + u, v - 10]
                            .map(|n| (f64::from(n) * radius / 13.95).round() as i32);
                        if remaining <= 0.7 {
                            plot(size * f64::from(point[0]), size * f64::from(point[1]));
                        } else {
                            ends.push((point, ()));
                        }
                    }
                }
            }
        }
        if ends.is_empty() {
            return mask;
        }
    }
    // Keep one set of star dots from the particle handoff through the turn.
    let mut seeds = Vec::new();
    let span = (1.23 * radius).ceil() as i32;
    for y in -span..=span {
        for x in -span..=span {
            let (a, b) = (f64::from(x), f64::from(y));
            if star(a, b, radius) {
                if ends.is_empty() {
                    plot(a, b);
                } else {
                    seeds.push(([x, y], ()));
                }
            }
        }
    }
    for (i, (([x, y], _), ([u, v], _))) in pairs(seeds, ends).enumerate() {
        let t = ((1.0 - remaining / MORPH - 0.075 * noise(i as u32)) / 0.555).clamp(0.0, 1.0);
        let q = t * t * (3.0 - 2.0 * t);
        let travel = |a, b| f64::from(a) * (1.0 - q) + size * f64::from(b) * q;
        plot(travel(x, u), travel(y, v));
    }
    mask
}

pub(super) fn render(
    area: Rect,
    buffer: &mut Buffer,
    entrance: Option<Duration>,
    sky_time: Duration,
    blossom: Option<(Rect, &EmptyStateAnimation)>,
    model: &str,
) -> Option<Duration> {
    if area.is_empty()
        || area.width > WIDTH
        || area.height > HEIGHT
        || area.intersection(buffer.area).is_empty()
    {
        return None;
    }
    let seconds = if blossom.is_some() { DRIFT + TURN } else { 2.4 };
    let duration = Duration::from_secs_f64(seconds);
    let time = entrance.unwrap_or(duration).as_secs_f64().min(seconds);
    let progress = time / seconds;
    let phase = (sky_time.as_secs_f64() / 8.0).fract();
    let flight = blossom.filter(|_| time < DRIFT);
    let remaining = seconds - time;
    let angle = if blossom.is_some() {
        FRAC_PI_2 * (remaining / TURN).powf(1.4)
    } else {
        FRAC_PI_2 * (remaining / seconds).powi(3)
    };
    let width = f64::from(area.width);
    let rows = f64::from(area.height);
    let radius = (rows * 0.93).min(width * 0.30);
    // A fixed quarter turn keeps particle destinations stable as the star moves.
    let pose = if flight.is_some() { FRAC_PI_2 } else { angle };
    let version = glyphs(model);
    let digits = version.filter(|_| remaining <= MORPH);
    let mark = mark(area, radius, digits, remaining, pose);
    let styles = palette();
    let t = (remaining / (seconds * 0.80)).min(1.0);
    let travel = t * t * (3.0 - 2.0 * t) * if blossom.is_some() { 1.0 } else { 0.4 };
    let mut lights = Vec::new();
    let mut sky = [[(0u8, 0u8); WIDTH as usize]; HEIGHT as usize];
    for y in 0..4 * area.height {
        for x in 0..2 * area.width {
            let px = f64::from(x) - width;
            let py = f64::from(y);
            let dy = py - (rows * 1.12).round();
            if px.hypot(dy) < radius * 1.23
                || (version.is_some() && px.abs() < radius * 1.78 && dy.abs() < radius * 0.98)
            {
                continue;
            }
            let u = px / width;
            let depth = py / (rows * 4.0) - 0.58 - 0.30 * u * u;
            let rim = (-depth.abs() * 34.0).exp();
            let haze = (-depth.abs() * if depth > 0.0 { 7.0 } else { 22.0 }).exp();
            let intensity = (1.0 - u * u) * (0.012 + 0.93 * rim + 0.245 * haze);
            let seed = ((px as i32 + 65) + py as i32 * 131) as u32;
            let scatter = noise(seed);
            if scatter >= intensity {
                continue;
            }
            let wave = (1.0 - (u.abs() - progress * 1.7).abs() * 5.0).max(0.0);
            let mut brightness =
                (2.0 + 13.0 * rim + 7.0 * intensity + 10.0 * wave + (scatter * 19.0) % 6.0)
                    .min(30.0);
            // Stars have independent distances. Below the rim, nearer lights lie lower.
            let near = if depth < -0.10 {
                let near = noise(seed + 7919).powi(2);
                brightness += 10.0 * near;
                let pulse = (TAU * (phase + scatter * 1000.0)).cos().max(0.0).powi(4);
                brightness += (40.0 - brightness) * pulse * progress.powi(3);
                near
            } else {
                0.17 + 2.1 * depth.max(0.0)
            };
            // Advance and slide the camera. Keep the rim curved as its lights pass by.
            let z = near * travel;
            let sx = (u + 0.56 * z) / (1.0 + z);
            let sy = if depth < -0.10 {
                (py + rows * 1.48 * z) / (1.0 + z)
            } else {
                4.0 * rows * (0.58 + 0.30 * sx * sx + depth / (1.0 + z))
            };
            let ax = width * (1.0 + sx);
            if flight.is_some() {
                // Pair by fixed landing site even while its projection moves.
                lights.push(([i32::from(x), i32::from(y)], Some([ax, sy])));
            }
            let (x, y) = (ax.round() as usize, sy.round() as usize);
            let (dots, light) = &mut sky[y / 4][x / 2];
            *dots |= BITS[y % 4 * 2 + x % 2];
            *light = (*light).max(brightness as u8);
        }
    }
    for y in 0..area.height {
        let gleam = time > DRIFT
            && time < seconds
            && (TAU * ((time - DRIFT) * 2.0 / TURN - f64::from(y) * 0.1)).sin() > 0.86;
        for x in 0..area.width {
            let face = mark[usize::from(y)][usize::from(x)];
            let (dots, light) = &mut sky[usize::from(y)][usize::from(x)];
            if face != 0 {
                *light = if gleam { 40 } else { STAR as u8 };
            }
            if flight.is_some() {
                lights.extend(unpack(x, y, face).map(|pos| (pos, None)));
            } else if let Some(cell) = buffer.cell_mut((area.x + x, area.y + y)) {
                cell.reset();
                let dots = *dots | face;
                if dots != 0 {
                    cell.set_char(char::from_u32(0x2800 + u32::from(dots)).unwrap_or(' '))
                        .set_style(styles[usize::from(*light)]);
                }
            }
        }
    }
    if let Some((origin, source)) = flight {
        let mut seeds = Vec::new();
        source.paint_dots(origin, |x, y, dots, ink| {
            seeds.extend(unpack(x, y, dots).map(|pos| (pos, ink)))
        });
        if seeds.is_empty() || lights.is_empty() {
            return render(
                area, buffer, entrance, sky_time, /*blossom*/ None, model,
            );
        }
        let bounds = origin.union(area);
        let rotate = turn(angle);
        for (i, (seed, end)) in pairs(seeds, lights).enumerate() {
            let ([x, y], ink) = seed;
            let ([u, v], projected) = end;
            let dx = f64::from(x) - f64::from(origin.x) * 2.0 - f64::from(origin.width);
            let dy = f64::from(y) - f64::from(origin.y) * 4.0 - f64::from(origin.height) * 2.0;
            let bx = f64::from(u) - width;
            let speed = noise(i as u32);
            let (gx, gy, light, finish) = if let Some([gx, gy]) = projected {
                let light = sky[gy.round() as usize / 4][gx.round() as usize / 2].1;
                let finish = (0.52 + 0.004 * bx.abs() + 0.27 * speed).min(1.0);
                (gx, gy, usize::from(light), finish)
            } else {
                let cy = (rows * 1.12).round();
                let [nx, ny] = rotate(cy - f64::from(v), bx);
                (width + nx, cy + ny, STAR, 0.48 + 0.12 * speed)
            };
            let tx = gx - f64::from(x - 2 * i32::from(area.x));
            let ty = gy - f64::from(y - 4 * i32::from(area.y));
            let q = (time / (DRIFT * finish)).min(1.0);
            let q = q * q * (3.0 - 2.0 * q);
            let arrive = q * q * (2.0 - q);
            let coast = (TAU * 0.5 * q).sin() * (0.4 + 0.65 * noise(i as u32 + 1));
            let curl = (0.68 * q - 0.17) * coast;
            let vx = 0.54 * dx - 0.56 * dy;
            let vy = 0.26 * dy + 0.52 * dx;
            // Nearby ribbons open further, then return to the same plane on arrival.
            let z = coast * (0.24 * (0.11 * dx + 0.09 * dy).sin() + 0.09 * (speed - 0.5));
            let parallax = |base: f64, drift: f64| (z * base + drift) / (1.0 - z);
            let slide = parallax(dx + arrive * tx, coast * vx - curl * vy);
            let px = x + (arrive * tx + slide).round() as i32;
            // Slow vertical drift near the caption instead of piling dots up against it.
            let line = f64::from(y) + arrive * ty;
            let bend = parallax(dy + arrive * ty, coast * vy + curl * vx);
            let edge = if bend < 0.0 { bounds.y } else { area.bottom() };
            let room = (4.0 * f64::from(edge) - line).abs().max(1.0);
            let py = (line + room * (bend / room).tanh()).round() as i32;
            let px = px.clamp(2 * i32::from(bounds.x), 2 * i32::from(bounds.right()) - 1);
            let py = py.clamp(4 * i32::from(bounds.y), 4 * i32::from(area.bottom()) + 3);
            if let Some(cell) = buffer.cell_mut(((px / 2) as u16, (py / 4) as u16)) {
                let mask = cell.symbol().chars().next().unwrap_or(' ') as u32;
                let bit = BITS[(py % 4 * 2 + px % 2) as usize];
                let lit = q > 0.18 + 0.40 * speed;
                cell.reset();
                cell.set_char(char::from_u32(mask.max(0x2800) | u32::from(bit)).unwrap_or(' '))
                    .set_style(if lit { styles[light] } else { ink });
            }
        }
    }
    Some(match entrance {
        Some(time) if time < duration => Duration::from_millis(50).min(duration - time),
        _ => Duration::from_millis(200),
    })
}

fn unpack(x: u16, y: u16, dots: u8) -> impl Iterator<Item = [i32; 2]> {
    BITS.into_iter().enumerate().filter_map(move |(k, bit)| {
        (dots & bit != 0).then_some([
            2 * i32::from(x) + (k % 2) as i32,
            4 * i32::from(y) + (k / 2) as i32,
        ])
    })
}

type Dot<T> = ([i32; 2], T);

/// Repeat points on the smaller side so every source and destination has a partner.
fn pairs<T: Copy, U: Copy>(
    mut from: Vec<Dot<T>>,
    mut to: Vec<Dot<U>>,
) -> impl Iterator<Item = (Dot<T>, Dot<U>)> {
    order(&mut from, /*axis*/ 0);
    order(&mut to, /*axis*/ 0);
    let n = from.len().max(to.len());
    (0..n).map(move |i| (from[i * from.len() / n], to[i * to.len() / n]))
}

/// Bisect both dot clouds on alternating axes so neighbors tend to travel together.
fn order<T>(dots: &mut [Dot<T>], axis: usize) {
    let mid = dots.len() / 2;
    if mid != 0 {
        dots.select_nth_unstable_by_key(mid, |(p, _)| (p[axis], p[1 - axis]));
        order(&mut dots[..mid], 1 - axis);
        order(&mut dots[mid..], 1 - axis);
    }
}
