//! macOS: ScreenCaptureKit, via the `xcap` crate. The system asks for the
//! "Screen Recording" permission the first time.

use super::{label, Display, Latest, Picture};
use anyhow::{anyhow, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use xcap::{FrameReceiver, Monitor, VideoRecorder};

fn monitors() -> Result<Vec<Monitor>> {
    Monitor::all().map_err(|e| anyhow!("listing displays: {e}"))
}

pub fn displays() -> Result<Vec<Display>> {
    let mut out = Vec::new();
    for (i, m) in monitors()?.into_iter().enumerate() {
        let id = m.id().map_err(|e| anyhow!("display id: {e}"))?.to_string();
        let primary = m.is_primary().unwrap_or(false);
        let size = m.width().ok().zip(m.height().ok());
        let label = label(i, &m.name().unwrap_or_default(), size, primary);
        out.push(Display { id, label, primary });
    }
    Ok(out)
}

fn record(display_id: &str) -> Result<(VideoRecorder, FrameReceiver)> {
    let monitor = monitors()?
        .into_iter()
        .find(|m| m.id().is_ok_and(|id| id.to_string() == display_id))
        .ok_or_else(|| anyhow!("display {display_id} is no longer connected"))?;
    let (recorder, frames) = monitor.video_recorder().map_err(|e| {
        anyhow!("starting screen capture: {e} (is Screen Recording allowed for Dualen?)")
    })?;
    recorder.start().map_err(|e| anyhow!("starting screen capture: {e}"))?;
    Ok((recorder, frames))
}

pub struct Backend {
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Backend {
    pub fn start(display_id: &str, _fps: u32, latest: Latest) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = sync_channel(1);
        let thread = std::thread::spawn({
            let (display_id, stop, finished) =
                (display_id.to_string(), stop.clone(), finished.clone());
            move || {
                // The recorder cannot change threads, so it lives on this one.
                let (recorder, frames) = match record(&display_id) {
                    Ok(recording) => recording,
                    Err(e) => return drop(started_tx.send(Err(e))),
                };
                let _ = started_tx.send(Ok(()));

                while !stop.load(Ordering::Relaxed) {
                    match frames.recv_timeout(Duration::from_millis(100)) {
                        Ok(frame) => {
                            *latest.lock().unwrap() = Some(Arc::new(Picture {
                                format: "rgba",
                                width: frame.width,
                                height: frame.height,
                                data: frame.raw,
                            }));
                        }
                        // Nothing changed on screen.
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = recorder.stop();
                finished.store(true, Ordering::Relaxed);
            }
        });
        started_rx.recv().context("the screen capture thread stopped")??;

        Ok(Self { stop, finished, thread: Some(thread) })
    }

    pub fn first_frame_timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
