//! Drives an `ffmpeg` subprocess that takes raw video frames on stdin and raw
//! PCM audio from a local socket, encodes them to H.264/AAC, and writes a
//! rolling HLS playlist that `stream_server` serves to the TV.
//!
//! `ffmpeg.exe` is looked up next to Dualen first, so it does not have to be
//! installed on the system.

use crate::video::{Latest, Picture};
use anyhow::{Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub fps: u32,
    /// The picture is scaled down (never up) to fit within this size.
    pub max_width: u32,
    pub max_height: u32,
    pub hls_segment_seconds: u32,
}

/// The bundled ffmpeg if present, otherwise whatever is on `PATH`.
pub fn ffmpeg_path() -> PathBuf {
    let bundled = std::env::current_exe().ok().and_then(|exe| {
        let dir = exe.parent()?;
        let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
        [dir.join(&name), dir.join("ffmpeg").join(&name)]
            .into_iter()
            .find(|p| p.is_file())
    });
    bundled.unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

/// A command running [`ffmpeg_path`].
pub fn ffmpeg_command() -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(ffmpeg_path());
    // Stops ffmpeg from opening its own console window in tray mode.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command
}

/// A running ffmpeg process. Dropping it kills the process.
pub struct Encoder {
    child: Child,
    stop: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
}

impl Encoder {
    /// `log` receives ffmpeg's messages; `None` sends them to our console.
    pub fn start(
        cfg: &EncoderConfig,
        first: Arc<Picture>,
        latest: Latest,
        audio_port: u16,
        hls_dir: &Path,
        log: Option<File>,
    ) -> Result<Self> {
        let fps = cfg.fps.max(1);
        let gop = (fps * cfg.hls_segment_seconds.max(1)).to_string();
        let scale = format!(
            "scale=w='min({},iw)':h='min({},ih)':force_original_aspect_ratio=decrease:\
             force_divisible_by=2,format=yuv420p",
            cfg.max_width, cfg.max_height
        );
        let path = ffmpeg_path();

        let mut child = ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "warning", "-y"])
            // Input 0: raw BGRA frames on stdin.
            .args(["-probesize", "32", "-analyzeduration", "0"])
            .args(["-f", "rawvideo", "-pix_fmt", first.format])
            .args(["-video_size", &format!("{}x{}", first.width, first.height)])
            .args(["-framerate", &fps.to_string(), "-i", "pipe:0"])
            // Input 1: raw PCM from audio.rs.
            .args(["-probesize", "32", "-analyzeduration", "0"])
            .args(["-f", "f32le", "-ar", "48000", "-ac", "2"])
            .args(["-i", &format!("tcp://127.0.0.1:{audio_port}")])
            // Encode, with a bitrate cap that ordinary Wi-Fi can carry.
            .args(["-map", "0:v", "-map", "1:a", "-vf", &scale])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency"])
            .args(["-crf", "23", "-maxrate", "8M", "-bufsize", "8M"])
            .args(["-g", &gop, "-keyint_min", &gop, "-sc_threshold", "0"])
            .args(["-c:a", "aac", "-b:a", "128k"])
            // Rolling HLS playlist for the TV to pull.
            .args(["-f", "hls", "-hls_time", &cfg.hls_segment_seconds.max(1).to_string()])
            .args(["-hls_list_size", "6", "-hls_flags", "delete_segments+independent_segments"])
            .arg("-hls_segment_filename")
            .arg(hls_dir.join("seg_%05d.ts"))
            .arg(hls_dir.join("live.m3u8"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log.map_or_else(Stdio::inherit, Stdio::from))
            .spawn()
            .with_context(|| format!("could not start ffmpeg ({})", path.display()))?;

        let mut stdin = child.stdin.take().context("ffmpeg stdin not piped")?;
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut picture = first;
                let started = Instant::now();
                let mut written = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // Write as many frames as the clock says are due, repeating
                    // the last one while the screen is static.
                    let due = (started.elapsed().as_secs_f64() * f64::from(fps)) as u64;
                    while written <= due && !stop.load(Ordering::Relaxed) {
                        if let Some(new) = latest.lock().unwrap().clone() {
                            if (new.width, new.height) == (picture.width, picture.height) {
                                picture = new;
                            }
                        }
                        if stdin.write_all(&picture.data).is_err() {
                            return; // ffmpeg exited
                        }
                        written += 1;
                    }
                    std::thread::sleep(Duration::from_secs(1) / fps / 2);
                }
            }
        });

        Ok(Self { child, stop, writer: Some(writer) })
    }

    pub fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
