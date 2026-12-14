//! System-audio capture: whatever the computer is playing.
//!
//! PCM (f32, 48 kHz, stereo) is sent to ffmpeg over a loopback TCP socket.
//! Some systems deliver nothing while no sound is playing, so gaps are filled
//! with silence; otherwise ffmpeg would stall waiting for audio.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use self::linux as platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use self::macos as platform;

use anyhow::{Context, Result};
use std::io::{self, ErrorKind, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: usize = 48_000;
pub const BYTES_PER_FRAME: usize = 2 * 4; // stereo f32

/// A running audio feed. Dropping it stops the thread.
pub struct AudioFeed {
    pub port: u16,
    /// When the first sample was captured.
    pub epoch: Arc<OnceLock<Instant>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioFeed {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("audio socket")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();

        let stop = Arc::new(AtomicBool::new(false));
        let epoch: Arc<OnceLock<Instant>> = Arc::default();
        let thread = std::thread::spawn({
            let (stop, epoch) = (stop.clone(), epoch.clone());
            move || feed(listener, &stop, &epoch)
        });

        Ok(Self { port, epoch, stop, thread: Some(thread) })
    }
}

impl Drop for AudioFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Where a platform's capture loop delivers samples.
pub struct Sink {
    pipe: TcpStream,
    started: Instant,
    sent_frames: usize,
}

impl Sink {
    /// Sends interleaved stereo f32 samples.
    pub fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sent_frames += bytes.len() / BYTES_PER_FRAME;
        self.pipe.write_all(bytes)
    }

    /// Call regularly: pads with silence when more than 60 ms behind the wall
    /// clock, up to 20 ms behind.
    pub fn keep_up(&mut self) -> io::Result<()> {
        let expected = (self.started.elapsed().as_secs_f64() * SAMPLE_RATE as f64) as usize;
        if expected > self.sent_frames + SAMPLE_RATE * 60 / 1000 {
            let missing = expected - self.sent_frames - SAMPLE_RATE / 50;
            self.push(&vec![0; missing * BYTES_PER_FRAME])?;
        }
        Ok(())
    }
}

fn feed(listener: TcpListener, stop: &AtomicBool, epoch: &OnceLock<Instant>) {
    // Wait for ffmpeg to connect before pulling any audio.
    let pipe = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return tracing::error!("audio socket: {e}"),
        }
    };
    if let Err(e) = pipe.set_nonblocking(false) {
        return tracing::error!("audio socket: {e}");
    }

    let started = *epoch.get_or_init(Instant::now);
    let mut sink = Sink { pipe, started, sent_frames: 0 };
    if let Err(e) = platform::capture(&mut sink, stop) {
        tracing::error!("audio capture failed, casting without sound: {e:#}");
        while !stop.load(Ordering::Relaxed) && sink.keep_up().is_ok() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
