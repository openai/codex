//! Play generated recap audio in a stream that fades smoothly on mute.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use cpal::FromSample;
use cpal::SampleFormat;
use cpal::SizedSample;
use cpal::traits::DeviceTrait;
use cpal::traits::HostTrait;
use cpal::traits::StreamTrait;

pub(super) const SAMPLE_RATE: u32 = 48_000;

pub(super) struct Audio {
    _stream: cpal::Stream,
    control: Arc<Control>,
}

struct Control {
    enabled: AtomicBool,
    failed: AtomicBool,
}

pub(super) async fn prepare(cues: [f64; 5]) -> io::Result<Vec<[f32; 2]>> {
    tokio::task::spawn_blocking(move || super::score::compose(cues))
        .await
        .map_err(io::Error::other)
}

impl Audio {
    pub(super) fn open(pcm: Arc<Vec<[f32; 2]>>, enabled: bool) -> Option<Self> {
        let device = cpal::default_host().default_output_device()?;
        let output = device.default_output_config().ok()?;
        let config = output.config();
        let control = Arc::new(Control {
            enabled: AtomicBool::new(enabled),
            failed: AtomicBool::new(false),
        });
        let mixer = mixer(pcm, config.sample_rate);
        let stream = match output.sample_format() {
            SampleFormat::I16 => build_output::<i16>(&device, config, mixer, &control),
            SampleFormat::I32 => build_output::<i32>(&device, config, mixer, &control),
            SampleFormat::U16 => build_output::<u16>(&device, config, mixer, &control),
            SampleFormat::F32 => build_output::<f32>(&device, config, mixer, &control),
            _ => return None,
        }
        .ok()?;
        stream.play().ok()?;
        Some(Self {
            _stream: stream,
            control,
        })
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        self.control.enabled.store(enabled, Ordering::Relaxed);
    }
}

fn build_output<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut mixer: impl FnMut(bool) -> [f32; 2] + Send + 'static,
    control: &Arc<Control>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let failure = Arc::clone(control);
    let control = Arc::clone(control);
    device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            if control.failed.load(Ordering::Relaxed) {
                data.fill(T::from_sample(0.0));
                return;
            }
            let enabled = control.enabled.load(Ordering::Relaxed);
            for frame in data.chunks_exact_mut(channels) {
                let [left, right] = mixer(enabled);
                if let [left_out, right_out, rest @ ..] = frame {
                    *left_out = T::from_sample(left);
                    *right_out = T::from_sample(right);
                    rest.fill(T::from_sample(0.0));
                } else if let [mono] = frame {
                    *mono = T::from_sample((left + right) * 0.5);
                }
            }
        },
        move |error| {
            if error.kind() != cpal::ErrorKind::Xrun {
                failure.failed.store(true, Ordering::Relaxed);
            }
        },
        None,
    )
}

// The device callback owns the resampling cursor and the 100 ms mute ramp.
fn mixer(pcm: Arc<Vec<[f32; 2]>>, output_rate: u32) -> impl FnMut(bool) -> [f32; 2] {
    let step = f64::from(SAMPLE_RATE) / f64::from(output_rate);
    let gain_step = 1.0 / (output_rate / 10).max(1) as f32;
    let mut cursor = 0.0;
    let mut gain = 0.0;
    move |enabled| {
        let frame = cursor as usize;
        let Some([left, right]) = pcm.get(frame).copied() else {
            return [0.0, 0.0];
        };
        let [next_left, next_right] = pcm.get(frame + 1).copied().unwrap_or_default();
        let fraction = (cursor - frame as f64) as f32;
        cursor += step;
        gain = if enabled {
            (gain + gain_step).min(1.0)
        } else {
            (gain - gain_step).max(0.0)
        };
        [
            (left + (next_left - left) * fraction) * gain,
            (right + (next_right - right) * fraction) * gain,
        ]
    }
}
