//! The two ffmpeg processes of a mirroring session: screen frames to VP8 and
//! captured sound to Opus, each delivered one frame at a time.

use crate::encoder::{ffmpeg_command, ffmpeg_path};
use crate::video::{Latest, Picture};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const OPUS_FRAME: Duration = Duration::from_millis(20);

/// An encoded frame, with the moment it was captured.
pub enum Media {
    Video { data: Vec<u8>, key: bool, captured: Instant },
    Audio { data: Vec<u8>, captured: Instant },
    /// An encoder stopped by itself.
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct VideoConfig {
    pub fps: u32,
    pub max_width: u32,
    pub max_height: u32,
}

fn spawn(args: &[&str], log: Option<&Path>, stdin: Stdio) -> Result<Child> {
    let stderr = match log {
        Some(path) => Stdio::from(File::options().create(true).append(true).open(path)?),
        None => Stdio::inherit(),
    };
    ffmpeg_command()
        .args(["-hide_banner", "-loglevel", "error", "-probesize", "32", "-analyzeduration", "0"])
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .with_context(|| format!("could not start ffmpeg ({})", ffmpeg_path().display()))
}

/// A running ffmpeg and its helper threads. Dropping it kills the process.
pub struct Encoder {
    child: Child,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Runs `parse` over ffmpeg's output and reports if it ends unexpectedly.
fn read_output(
    out: ChildStdout,
    what: &'static str,
    stop: Arc<AtomicBool>,
    media: Sender<Media>,
    parse: impl FnOnce(ChildStdout, &Sender<Media>) -> io::Result<()> + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = parse(out, &media);
        if !stop.load(Ordering::Relaxed) {
            let _ = media.send(Media::Failed(what));
        }
    })
}

/// Starts a VP8 encoder sampling `latest` at a fixed rate. It begins with a
/// key frame and takes frames of `first`'s size.
pub fn video(
    cfg: VideoConfig,
    bitrate: u32,
    first: Arc<Picture>,
    latest: Latest,
    log: Option<&Path>,
    media: Sender<Media>,
) -> Result<Encoder> {
    let fps = cfg.fps.max(1);
    let size = format!("{}x{}", first.width, first.height);
    let rate = fps.to_string();
    let scale = format!(
        "scale=w='min({},iw)':h='min({},ih)':force_original_aspect_ratio=decrease:\
         force_divisible_by=2,format=yuv420p",
        cfg.max_width, cfg.max_height
    );
    let bits = bitrate.to_string();
    let buffer = (bitrate / 4).to_string();
    // The TV can ask for a key frame at any time; the encoder is restarted
    // then, so regular ones can be rare.
    let gop = (fps * 2).to_string();
    let args = [
        "-f", "rawvideo", "-pix_fmt", first.format, "-video_size", &size, "-framerate", &rate,
        "-i", "pipe:0",
        "-vf", &scale, "-fps_mode", "passthrough",
        "-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-threads", "4",
        "-slices", "4", "-lag-in-frames", "0", "-auto-alt-ref", "0", "-error-resilient", "1",
        "-g", &gop, "-b:v", &bits, "-maxrate", &bits, "-bufsize", &buffer,
        "-flush_packets", "1", "-f", "ivf", "pipe:1",
    ];
    let mut child = spawn(&args, log, Stdio::piped())?;
    let mut stdin = child.stdin.take().context("ffmpeg stdin not piped")?;
    let stdout = child.stdout.take().context("ffmpeg stdout not piped")?;
    let stop = Arc::new(AtomicBool::new(false));

    // Frames come out in the order they went in, so capture times queue up.
    let times: Arc<Mutex<VecDeque<Instant>>> = Arc::default();

    let writer = std::thread::spawn({
        let (stop, times) = (stop.clone(), times.clone());
        move || {
            let mut picture = first;
            let period = Duration::from_secs(1) / fps;
            let mut next = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if let Some(new) = latest.lock().unwrap().clone() {
                    // A new size needs a new encoder; the session does that.
                    if (new.width, new.height) == (picture.width, picture.height) {
                        picture = new;
                    }
                }
                times.lock().unwrap().push_back(Instant::now());
                if stdin.write_all(&picture.data).is_err() {
                    return;
                }
                // If we fell behind, skip ticks rather than queue old frames.
                next = (next + period).max(Instant::now());
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        }
    });

    let reader = read_output(stdout, "video", stop.clone(), media, move |mut out, media| {
        out.read_exact(&mut [0u8; 32])?; // IVF file header
        loop {
            let mut header = [0u8; 12];
            out.read_exact(&mut header)?;
            let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let mut data = vec![0; length];
            out.read_exact(&mut data)?;
            // VP8: the lowest bit of the first byte is 0 for a key frame.
            let key = data.first().is_some_and(|b| b & 1 == 0);
            let captured = times.lock().unwrap().pop_front().unwrap_or_else(Instant::now);
            if media.send(Media::Video { data, key, captured }).is_err() {
                return Ok(());
            }
        }
    });

    Ok(Encoder { child, stop, threads: vec![writer, reader] })
}

/// Starts an Opus encoder reading PCM from `audio.rs` on `port`. `epoch` is
/// when the first sample was captured.
pub fn audio(
    port: u16,
    epoch: Arc<OnceLock<Instant>>,
    log: Option<&Path>,
    media: Sender<Media>,
) -> Result<Encoder> {
    let input = format!("tcp://127.0.0.1:{port}");
    let args = [
        "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", &input,
        "-c:a", "libopus", "-b:a", "128k", "-frame_duration", "20",
        // One page per packet, flushed at once.
        "-page_duration", "20000", "-flush_packets", "1", "-f", "ogg", "pipe:1",
    ];
    let mut child = spawn(&args, log, Stdio::null())?;
    let stdout = child.stdout.take().context("ffmpeg stdout not piped")?;
    let stop = Arc::new(AtomicBool::new(false));

    let reader = read_output(stdout, "audio", stop.clone(), media, move |out, media| {
        let mut count = 0u32;
        read_ogg_packets(out, |data| {
            if data.starts_with(b"OpusHead") || data.starts_with(b"OpusTags") {
                return true;
            }
            let captured = *epoch.get_or_init(Instant::now) + OPUS_FRAME * count;
            count += 1;
            media.send(Media::Audio { data, captured }).is_ok()
        })
    });

    Ok(Encoder { child, stop, threads: vec![reader] })
}

/// Splits an Ogg stream into packets until `packet` returns `false`.
fn read_ogg_packets(
    mut input: impl Read,
    mut packet: impl FnMut(Vec<u8>) -> bool,
) -> io::Result<()> {
    let mut pending = Vec::new();
    loop {
        let mut header = [0u8; 27];
        input.read_exact(&mut header)?;
        if &header[..4] != b"OggS" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut segments = vec![0u8; usize::from(header[26])];
        input.read_exact(&mut segments)?;
        for length in segments {
            let from = pending.len();
            pending.resize(from + usize::from(length), 0);
            input.read_exact(&mut pending[from..])?;
            // A segment shorter than 255 bytes ends a packet.
            if length < 255 && !packet(std::mem::take(&mut pending)) {
                return Ok(());
            }
        }
    }
}
