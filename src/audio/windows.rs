//! Windows: WASAPI loopback, via the `wasapi` crate.

use super::{Sink, SAMPLE_RATE};
use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wasapi::{get_default_device, Direction, SampleType, ShareMode, WaveFormat};

const CHANNELS: usize = 2;
const BITS_PER_SAMPLE: usize = 32; // f32

/// Records the default output until stopped. The recording is reopened when
/// that output changes (headphones plugged in, say) or stops working, as it
/// would otherwise stay silent for the rest of the cast.
pub fn capture(sink: &mut Sink, stop: &AtomicBool) -> Result<()> {
    wasapi::initialize_mta().ok().context("COM initialize_mta failed")?;

    let mut last_error = String::new();
    while !stop.load(Ordering::Relaxed) && sink.keep_up().is_ok() {
        match record(sink, stop) {
            Ok(()) => last_error.clear(),
            Err(e) => {
                let error = format!("{e:#}");
                if error != last_error {
                    tracing::warn!("audio capture failed, trying again: {error}");
                    last_error = error;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Ok(())
}

fn default_output_id() -> Option<String> {
    get_default_device(&Direction::Render).ok()?.get_id().ok()
}

/// Returns when stopped, when ffmpeg exits or when the default output changes.
fn record(sink: &mut Sink, stop: &AtomicBool) -> Result<()> {
    // Loopback capture opens the *render* (speaker) device in capture
    // direction, which records whatever is playing.
    let device = get_default_device(&Direction::Render)
        .map_err(|e| anyhow!("no default output device: {e}"))?;
    let mut client = device.get_iaudioclient().map_err(|e| anyhow!("get_iaudioclient: {e}"))?;
    let format = WaveFormat::new(
        BITS_PER_SAMPLE,
        BITS_PER_SAMPLE,
        &SampleType::Float,
        SAMPLE_RATE,
        CHANNELS,
        None,
    );
    let (_, min_period) = client.get_periods().map_err(|e| anyhow!("get_periods: {e}"))?;
    client
        .initialize_client(
            &format,
            min_period,
            &Direction::Capture,
            &ShareMode::Shared,
            true, // let Windows convert to our format
        )
        .map_err(|e| anyhow!("initialize_client (loopback): {e}"))?;
    let event = client.set_get_eventhandle().map_err(|e| anyhow!("set_get_eventhandle: {e}"))?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|e| anyhow!("get_audiocaptureclient: {e}"))?;
    client.start_stream().map_err(|e| anyhow!("start_stream: {e}"))?;

    let id = device.get_id().map_err(|e| anyhow!("get_id: {e}"))?;
    let mut checked = Instant::now();

    let mut queue: VecDeque<u8> = VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        // A timeout just means nothing is playing.
        let _ = event.wait_for_event(10);
        while capture
            .get_next_nbr_frames()
            .map_err(|e| anyhow!("get_next_nbr_frames: {e}"))?
            .unwrap_or(0)
            > 0
        {
            capture
                .read_from_device_to_deque(&mut queue)
                .map_err(|e| anyhow!("read_from_device_to_deque: {e}"))?;
        }

        if !queue.is_empty() {
            if sink.push(queue.make_contiguous()).is_err() {
                break; // ffmpeg exited
            }
            queue.clear();
        }
        if sink.keep_up().is_err() {
            break;
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if default_output_id().is_some_and(|now| now != id) {
                tracing::info!("the default sound output changed; recording the new one");
                break;
            }
        }
    }

    let _ = client.stop_stream();
    Ok(())
}
