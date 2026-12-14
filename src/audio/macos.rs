//! macOS 14.6 and later: a Core Audio tap on the default output, via the
//! `cpal` crate (building an input stream on an output device records it).

use super::{Sink, SAMPLE_RATE};
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// Converts interleaved audio to 48 kHz stereo by linear interpolation.
struct Resampler {
    channels: usize,
    /// Input frames consumed per output frame.
    step: f64,
    position: f64,
    previous: [f32; 2],
}

impl Resampler {
    fn convert(&mut self, input: &[f32]) -> Vec<u8> {
        let mut out = Vec::new();
        for frame in input.chunks_exact(self.channels) {
            let current = [frame[0], frame[self.channels.min(2) - 1]];
            while self.position < 1.0 {
                let mix = self.position as f32;
                for (previous, current) in self.previous.iter().zip(current) {
                    out.extend((previous + (current - previous) * mix).to_le_bytes());
                }
                self.position += self.step;
            }
            self.position -= 1.0;
            self.previous = current;
        }
        out
    }
}

pub fn capture(sink: &mut Sink, stop: &AtomicBool) -> Result<()> {
    let device = cpal::default_host().default_output_device().context("no default output device")?;
    let supported = device.default_output_config().map_err(|e| anyhow!("output format: {e}"))?;
    if supported.sample_format() != cpal::SampleFormat::F32 {
        bail!("unsupported sample format {}", supported.sample_format());
    }
    let config: cpal::StreamConfig = supported.into();
    let mut resampler = Resampler {
        channels: usize::from(config.channels),
        step: f64::from(config.sample_rate) / SAMPLE_RATE as f64,
        position: 0.0,
        previous: [0.0; 2],
    };

    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
    let stream = device
        .build_input_stream(
            config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let _ = tx.try_send(data.to_vec());
            },
            |e| tracing::warn!("audio capture: {e}"),
            None,
        )
        .map_err(|e| anyhow!("recording the system output (needs macOS 14.6): {e}"))?;
    stream.play().map_err(|e| anyhow!("starting audio capture: {e}"))?;

    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(samples) => {
                if sink.push(&resampler.convert(&samples)).is_err() {
                    break; // ffmpeg exited
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the audio stream ended"),
        }
        if sink.keep_up().is_err() {
            break;
        }
    }
    Ok(())
}
