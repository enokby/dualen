//! Windows: WASAPI loopback, via the `wasapi` crate.

use super::{Sink, SAMPLE_RATE};
use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use wasapi::{get_default_device, Direction, SampleType, ShareMode, WaveFormat};

const CHANNELS: usize = 2;
const BITS_PER_SAMPLE: usize = 32; // f32

pub fn capture(sink: &mut Sink, stop: &AtomicBool) -> Result<()> {
    wasapi::initialize_mta().ok().context("COM initialize_mta failed")?;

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
    }

    let _ = client.stop_stream();
    Ok(())
}
