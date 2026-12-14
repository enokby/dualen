//! Linux. On X11, ffmpeg's `x11grab` captures the chosen monitor (with the
//! mouse pointer). Wayland only allows capture through the desktop portal,
//! which asks the user which screen to share; that runs in a helper process,
//! because ending the process is what reliably ends the screen share.

use super::{label, Display, Latest, Picture};
use crate::encoder::ffmpeg_command;
use anyhow::{anyhow, Context, Result};
use std::io::{self, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use xcap::Monitor;

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}

fn monitors() -> Result<Vec<Monitor>> {
    Monitor::all().map_err(|e| anyhow!("listing displays: {e}"))
}

fn monitor(display_id: &str) -> Result<Monitor> {
    monitors()?
        .into_iter()
        .find(|m| m.id().is_ok_and(|id| id.to_string() == display_id))
        .ok_or_else(|| anyhow!("display {display_id} is no longer connected"))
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

pub struct Backend {
    child: Child,
    finished: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    wayland: bool,
}

/// X11 frames are yuv420p of one size: converting in the grabbing process is
/// what keeps 1080p at 30 fps. Wayland frames are RGBA, each prefixed with its
/// width and height.
fn read_frames(
    mut input: impl Read,
    fixed_size: Option<(u32, u32)>,
    latest: &Latest,
) -> io::Result<()> {
    loop {
        let (width, height, format) = match fixed_size {
            Some((width, height)) => (width, height, "yuv420p"),
            None => {
                let mut header = [0u8; 8];
                input.read_exact(&mut header)?;
                (
                    u32::from_le_bytes(header[..4].try_into().unwrap()),
                    u32::from_le_bytes(header[4..].try_into().unwrap()),
                    "rgba",
                )
            }
        };
        let pixels = width as usize * height as usize;
        let length = if format == "rgba" { pixels * 4 } else { pixels * 3 / 2 };
        let mut data = vec![0; length];
        input.read_exact(&mut data)?;
        *latest.lock().unwrap() = Some(Arc::new(Picture { format, width, height, data }));
    }
}

impl Backend {
    pub fn start(display_id: &str, fps: u32, latest: Latest) -> Result<Self> {
        let monitor = monitor(display_id)?;
        let wayland = is_wayland();

        let (mut command, fixed_size) = if wayland {
            let mut command = Command::new(std::env::current_exe()?);
            command.args(["--wayland-capture", display_id]);
            (command, None)
        } else {
            let geometry = |e| anyhow!("display geometry: {e}");
            let (x, y) = (monitor.x().map_err(geometry)?, monitor.y().map_err(geometry)?);
            // yuv420p needs even sizes.
            let width = monitor.width().map_err(geometry)? & !1;
            let height = monitor.height().map_err(geometry)? & !1;
            let screen = std::env::var("DISPLAY").context("DISPLAY is not set")?;
            let mut command = ffmpeg_command();
            command
                .args(["-hide_banner", "-loglevel", "error", "-f", "x11grab"])
                .args(["-framerate", &fps.to_string()])
                .args(["-video_size", &format!("{width}x{height}")])
                .args(["-i", &format!("{screen}+{x},{y}")])
                .args(["-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"]);
            (command, Some((width, height)))
        };

        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting the screen capture")?;
        let stdout = child.stdout.take().context("capture stdout not piped")?;
        let finished = Arc::new(AtomicBool::new(false));
        let reader = std::thread::spawn({
            let finished = finished.clone();
            move || {
                let _ = read_frames(BufReader::new(stdout), fixed_size, &latest);
                finished.store(true, Ordering::Relaxed);
            }
        });

        Ok(Self { child, finished, reader: Some(reader), wayland })
    }

    pub fn first_frame_timeout(&self) -> Duration {
        // On Wayland the user first has to answer the screen-share dialog.
        Duration::from_secs(if self.wayland { 120 } else { 10 })
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Body of the helper process: share a screen through the portal and write its
/// frames to stdout until the parent kills us or closes the pipe.
pub fn wayland_helper(display_id: &str) -> Result<()> {
    let (recorder, frames) = monitor(display_id)?
        .video_recorder()
        .map_err(|e| anyhow!("asking to share the screen: {e}"))?;
    recorder.start().map_err(|e| anyhow!("starting the screen share: {e}"))?;

    let mut out = io::stdout().lock();
    for frame in frames {
        out.write_all(&frame.width.to_le_bytes())?;
        out.write_all(&frame.height.to_le_bytes())?;
        out.write_all(&frame.raw)?;
        out.flush()?;
    }
    Ok(())
}
