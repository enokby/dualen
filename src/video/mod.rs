//! Display enumeration and screen capture.
//!
//! Capture runs in the background and only keeps the most recent frame. The
//! encoder samples it at a fixed rate, because some systems deliver frames
//! only when something on screen changes.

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

use anyhow::{bail, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use platform::displays;
#[cfg(target_os = "linux")]
pub use platform::wayland_helper;

/// A screen connected to this computer.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// Identifies the monitor to the platform code.
    pub id: String,
    pub label: String,
    pub primary: bool,
}

/// "Display 2: Name (1920x1080) - main"
fn label(index: usize, name: &str, size: Option<(u32, u32)>, primary: bool) -> String {
    let mut label = format!("Display {}", index + 1);
    // Built-in laptop panels often have no friendly name.
    if !name.trim().is_empty() {
        label.push_str(&format!(": {}", name.trim()));
    }
    if let Some((w, h)) = size {
        label.push_str(&format!(" ({w}x{h})"));
    }
    if primary {
        label.push_str(" - main");
    }
    label
}

/// One frame without row padding.
pub struct Picture {
    /// ffmpeg's name for the layout of `data`.
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub type Latest = Arc<Mutex<Option<Arc<Picture>>>>;

/// A running capture of one display. Dropping it stops the capture.
pub struct ScreenCapture {
    backend: platform::Backend,
    pub latest: Latest,
}

impl ScreenCapture {
    pub fn start(display_id: &str, fps: u32) -> Result<Self> {
        let latest: Latest = Arc::default();
        let backend = platform::Backend::start(display_id, fps.max(1), latest.clone())?;
        Ok(Self { backend, latest })
    }

    /// Blocks until the first frame arrives; its size is what the encoder gets.
    pub fn first_frame(&self) -> Result<Arc<Picture>> {
        let deadline = Instant::now() + self.backend.first_frame_timeout();
        while Instant::now() < deadline {
            if let Some(picture) = self.latest.lock().unwrap().clone() {
                return Ok(picture);
            }
            if self.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("the screen capture produced no picture")
    }

    pub fn is_finished(&self) -> bool {
        self.backend.is_finished()
    }
}
