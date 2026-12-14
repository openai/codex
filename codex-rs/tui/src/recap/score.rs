//! Light Through Water. Map the original musical cues onto the viewer's scene boundaries.
//! Synthesize off the audio thread, leaving only resampling and volume to the device.

use super::audio::SAMPLE_RATE;
use Voice::*;
use std::f64::consts::TAU;

#[derive(Clone, Copy)]
enum Voice {
    Floor,
    Wash,
    Silk,
    Mallet,
}

// Voice, MIDI pitch, gain, start and end in the original 40-second score.
const NOTES: &[(Voice, u8, f64, f64, f64)] = &[
    (Floor, 38, 0.67, 0.22, 10.4),    // D2
    (Wash, 45, 0.58, 0.39, 11.1),     // A2
    (Silk, 50, 0.6, 0.82, 10.9),      // D3
    (Silk, 54, 0.46, 1.65, 9.2),      // F#3
    (Silk, 57, 0.42, 2.1, 10.7),      // A3
    (Silk, 64, 0.43, 2.8, 10.7),      // E4
    (Mallet, 69, 0.72, 1.46, 2.9),    // A4
    (Mallet, 74, 0.66, 3.53, 4.8),    // D5
    (Mallet, 76, 0.49, 5.2, 6.2),     // E5
    (Mallet, 78, 0.59, 7.05, 9.05),   // F#5
    (Mallet, 69, 0.49, 9.62, 11.2),   // A4
    (Floor, 43, 0.59, 10.1, 20.3),    // G2
    (Wash, 50, 0.56, 10.3, 20.6),     // D3
    (Silk, 59, 0.71, 11.2, 19.9),     // B3
    (Silk, 66, 0.45, 11.7, 19.7),     // F#4
    (Silk, 69, 0.36, 13.1, 19.4),     // A4
    (Mallet, 71, 0.65, 12.64, 14.2),  // B4
    (Mallet, 74, 0.61, 14.61, 15.97), // D5
    (Mallet, 69, 0.57, 16.64, 18.2),  // A4
    (Mallet, 66, 0.48, 18.36, 20.1),  // F#4
    (Floor, 45, 0.63, 19.45, 29.1),   // A2
    (Wash, 52, 0.56, 19.9, 29.2),     // E3
    (Silk, 54, 0.56, 20.8, 28.6),     // F#3
    (Silk, 61, 0.65, 21.95, 28.45),   // C#4
    (Silk, 71, 0.34, 23.6, 27.45),    // B4
    (Mallet, 76, 0.67, 22.26, 24.1),  // E5
    (Mallet, 81, 0.59, 24.3, 25.68),  // A5
    (Mallet, 78, 0.53, 25.84, 27.43), // F#5
    (Mallet, 76, 0.49, 27.41, 28.91), // E5
    (Floor, 38, 0.54, 28.8, 37.3),    // D2
    (Wash, 50, 0.61, 29.1, 37.8),     // D3
    (Silk, 57, 0.51, 29.5, 37.3),     // A3
    (Silk, 66, 0.51, 30.1, 37.5),     // F#4
    (Silk, 64, 0.38, 32.37, 38.4),    // E4
    (Mallet, 74, 0.62, 30.41, 32.36), // D5
    (Mallet, 71, 0.56, 32.71, 34.14), // B4
    (Mallet, 69, 0.48, 34.47, 36.1),  // A4
    (Mallet, 66, 0.47, 36.6, 38.4),   // F#4
];

const ARC: &[(f64, f64)] = &[
    (0.0, 0.0),
    (2.9, 0.78),
    (11.5, 0.89),
    (17.1, 0.95),
    (20.8, 0.86),
    (25.2, 1.17),
    (29.5, 0.97),
    (33.4, 0.83),
    (38.1, 0.52),
    (40.0, 0.0),
];

fn ease(t: f64) -> f64 {
    let x = t.clamp(0., 1.);
    x * x * (3. - 2. * x)
}

fn at(seconds: f64) -> usize {
    (seconds * f64::from(SAMPLE_RATE)).round() as usize
}

pub(super) fn compose(cues: [f64; 5]) -> Vec<[f32; 2]> {
    let retime = |t: f64| {
        let original = [0., 12.6, 24.3, 32.7, 40.];
        let i = original[1..].partition_point(|&x| x < t);
        cues[i] + (cues[i + 1] - cues[i]) * (t - original[i]) / (original[i + 1] - original[i])
    };
    let frames = at(cues[4]);
    let mut mix = vec![[0f32; 2]; frames];
    let mut room = vec![[0f32; 2]; frames];
    for (index, &(voice, pitch, gain, on, off)) in NOTES.iter().enumerate() {
        let (attack, release, level, tone, send, upper): (f64, f64, f64, f64, f32, f64) =
            match voice {
                Floor => (2.4, 3.1, 0.061, 0.17, 0.15, 0.),
                Wash => (2.25, 2.8, 0.03, 0.12, 0.42, 0.),
                Silk => (1.9, 3.5, 0.027, 0.28, 0.44, 0.14),
                Mallet => (0.16, 2.3, 0.035, 0.34, 0.38, 0.18),
            };
        let start = retime(on);
        let held = retime(off) - start;
        let pan = if matches!(voice, Floor) {
            0.
        } else {
            0.55 * (index as f64 * 2.4 + 0.3).sin()
        };
        let omega = TAU * 440. * 2f64.powf((f64::from(pitch) - 69.) / 12.);
        let angle = (pan + 1.) * TAU / 8.;
        let gains = [angle.cos() as f32, angle.sin() as f32];
        let first = at(start);
        for i in 0..at(held + release).min(frames - first) {
            let t = i as f64 / f64::from(SAMPLE_RATE);
            let drift = 0.17 * (TAU * 0.16 * t + index as f64).sin()
                + 0.26 * (TAU * 0.047 * t + start).sin();
            let phase = omega * t + drift;
            let body = 0.8 * phase.sin()
                + tone * (2. * phase + 0.4).sin()
                + 0.18 * (phase + omega * 0.0017 * t + 0.7).sin()
                + upper * (3. * phase - 0.23).sin();
            let envelope = ease(t / attack.min(held * 0.64)) * (1. - ease((t - held) / release));
            let decay = if matches!(voice, Mallet) {
                (-t / 2.6).exp()
            } else {
                1.
            };
            let sample = (body * envelope * decay * gain * level) as f32;
            for ch in 0..2 {
                let value = gains[ch] * sample;
                mix[first + i][ch] += value;
                room[first + i][ch] += send * value;
            }
        }
    }
    for echo in 1..=10 {
        let gain = 0.39 * 0.75f32.powi(echo - 1);
        for (ch, delay) in [0.089 * f64::from(echo), 0.101 * f64::from(echo) + 0.013]
            .into_iter()
            .enumerate()
        {
            for (dst, src) in mix.iter_mut().skip(at(delay)).zip(&room) {
                dst[ch] += gain * src[(ch + echo as usize) % 2];
            }
        }
    }
    let master = 10f64.powf(2.3 / 20.);
    for pair in ARC.windows(2) {
        let start = at(retime(pair[0].0));
        let end = at(retime(pair[1].0));
        for (i, sample) in mix[start..end].iter_mut().enumerate() {
            let t = ease(i as f64 / (end - start) as f64);
            let gain = (master * (pair[0].1 + (pair[1].1 - pair[0].1) * t)) as f32;
            sample[0] *= gain;
            sample[1] *= gain;
        }
    }
    mix
}
